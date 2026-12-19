//! The list + watch loop for one kind (see `docs/spikes/table-watch.md`).
//!
//! 1. Initial sync: a streaming list (`sendInitialEvents`) when the server supports it, else a
//!    paginated Table list. Rows are collected aside and swapped in when complete.
//! 2. Watch from the sync's resource version, with bookmarks. A stream that ends normally is
//!    resumed from the last resource version; a 410 (which arrives as an `ERROR` event inside an
//!    HTTP 200) relists; other errors back off and resume.
//! 3. APIs that cannot watch (405, metrics.k8s.io) are listed again on an interval instead. A
//!    watch the user may not open (403) is polled the same way, and the watch is tried again
//!    after successful polls, less and less often.
//! 4. A 403 or 404 is retried a few times with a short backoff before it is believed: an API
//!    server that just restarted can refuse requests while its authorizer warms up, and a
//!    recreated CRD is briefly not served.
//! 5. When the user may not list a namespaced kind in all namespaces, it is listed namespace by
//!    namespace instead ([`Engine::run_namespaced`]): in the namespaces the user filters on,
//!    else the context's default namespace, else every namespace the user can list. Lens calls
//!    these "accessible namespaces".
//!
//! Changes are published as snapshots at most every `publish_interval`, and only while someone
//! listens.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use tokio::sync::{Notify, Semaphore, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};

use crate::cluster::ClusterId;
use crate::read::{KindId, KindInfo};
use crate::redact;
use crate::store::{Feed, KindSnapshot, NamespaceLimit, RefusalCause, Store, SyncState};
use crate::table::{Column, EventType, FetchError, ListFormat, unix_now};

use super::hub::Hub;
use super::source::{EventStream, Source, WatchRequest};

#[derive(Debug, Clone)]
pub(crate) struct EngineConfig {
    pub page_size: u32,
    /// Server-side watch timeout; the stream then ends and is resumed.
    pub watch_timeout_secs: u32,
    /// Minimum time between two snapshots of one kind.
    pub publish_interval: Duration,
    pub poll_interval: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// Retry interval when the server refuses a list (403, 404) for good.
    pub denied_retry: Duration,
    /// How many 403s or 404s in a row are retried with `denied_backoff_min` before they are
    /// believed.
    pub transient_denials: u32,
    pub denied_backoff_min: Duration,
    /// After that, the first wait before the next try; it doubles up to `denied_retry`.
    pub denied_wait_min: Duration,
    /// Silence on a watch after which the connection counts as dead.
    pub watch_stall: Duration,
}

impl EngineConfig {
    /// The defaults with the retry timings of `timing`.
    pub fn with_timing(timing: &crate::handle::WatchTiming) -> Self {
        EngineConfig {
            backoff_min: timing.backoff_min,
            backoff_max: timing.backoff_max,
            denied_backoff_min: timing.denied_backoff_min,
            ..EngineConfig::default()
        }
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        let timing = crate::handle::WatchTiming::default();
        EngineConfig {
            page_size: 500,
            watch_timeout_secs: 290,
            publish_interval: Duration::from_millis(100),
            poll_interval: Duration::from_secs(15),
            backoff_min: timing.backoff_min,
            backoff_max: timing.backoff_max,
            denied_retry: Duration::from_secs(300),
            transient_denials: 3,
            denied_backoff_min: timing.denied_backoff_min,
            denied_wait_min: Duration::from_secs(5),
            watch_stall: Duration::from_secs(150),
        }
    }
}

struct Backoff {
    next: Duration,
    min: Duration,
    max: Duration,
}

impl Backoff {
    fn new(config: &EngineConfig) -> Self {
        Self::between(config.backoff_min, config.backoff_max)
    }

    fn between(min: Duration, max: Duration) -> Self {
        Backoff {
            next: min,
            min,
            max: max.max(min),
        }
    }

    /// The next delay, doubling up to the maximum, with up to 25% jitter so many kinds do not
    /// reconnect in lockstep after a network drop.
    fn next(&mut self) -> Duration {
        let base = self.next;
        self.next = (self.next * 2).min(self.max);
        jittered(base)
    }

    fn reset(&mut self) {
        self.next = self.min;
    }
}

/// `delay` plus up to 25% jitter, so the kinds of a cluster do not retry in lockstep after a
/// network drop or an API-server restart. Every retry and poll delay goes through this.
fn jittered(delay: Duration) -> Duration {
    delay + delay.mul_f64(jitter_fraction(jitter_entropy()))
}

/// Fresh bits for one jitter: the clock, hashed with a per-call random key.
fn jitter_entropy() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    keyed(nanos)
}

/// `value` hashed with a new random key, so two kinds that read the same clock value still get
/// different jitter.
fn keyed(value: u128) -> u64 {
    use std::hash::BuildHasher as _;
    std::collections::hash_map::RandomState::new().hash_one(value)
}

/// A jitter between 0 and 25%, spread evenly whichever bits of `entropy` vary. (A raw clock
/// reading is not enough: macOS clocks tick in microseconds, so the low digits of the
/// nanoseconds are always zero there.)
fn jitter_fraction(entropy: u64) -> f64 {
    // splitmix64's finalizer: every input bit affects every output bit.
    let mut z = entropy.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    // `% 1000` keeps the value exact as an f64.
    (z % 1000) as f64 / 4000.0
}

/// Bound headers and individual list pages separately from an established watch.
async fn request<T>(future: impl Future<Output = Result<T, FetchError>>) -> Result<T, FetchError> {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .unwrap_or_else(|_| Err(FetchError::Other("the API request timed out".into())))
}

enum StreamEnd {
    /// The server ended the stream (its timeout). Resume from the last resource version.
    Closed {
        events: usize,
    },
    /// The streaming list delivered every initial object.
    InitialEnd,
    /// 410: relist.
    Expired,
    Failed(FetchError),
}

/// The namespaces a namespace-limited list may use, shared by every kind of a cluster and kept
/// current by the cluster manager.
pub(crate) type Scope = watch::Receiver<Arc<[String]>>;

pub(crate) struct Engine {
    cluster: ClusterId,
    id: KindId,
    kind: KindInfo,
    /// `Some` for one lane of a namespace-limited list: everything is listed in that namespace.
    namespace: Option<String>,
    /// Where to list when all namespaces are refused. `None` for lanes and cluster-scoped kinds.
    scope: Option<Scope>,
    source: Arc<dyn Source>,
    hub: Arc<Hub>,
    epoch: u64,
    config: Arc<EngineConfig>,
    /// Limits concurrent initial lists per cluster.
    limiter: Arc<Semaphore>,
    store: Store,
    /// The rows from before an outage, shown (never as current) until the first list lands.
    held: Option<Arc<KindSnapshot>>,
    state: SyncState,
    feed: Feed,
    synced_once: bool,
    dirty: bool,
    /// `state` is synced but the hub has not been told: the next snapshot says so with the rows.
    synced_held: bool,
    last_publish: Option<Instant>,
    /// 403s and 404s of lists in a row; reset by a successful list.
    denials: u32,
    /// 403s and 404s of watches in a row; reset when a watch opens.
    watch_denials: u32,
    /// The wait after a refusal that was believed; grows up to `denied_retry`.
    denied_wait: Backoff,
    /// How long until a refused watch is tried again, while polling instead.
    watch_retry: Backoff,
    /// For a lane of a namespace-limited list: the merged list's hub, whose listeners decide
    /// whether the lane builds snapshots and skips the list queue.
    parent: Option<Arc<Hub>>,
    /// Lists namespace by namespace ([`Engine::run_namespaced`]): the rows are the lanes', so
    /// the merger decides what stays published while nobody reads them.
    merging: bool,
}

impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cluster: ClusterId,
        kind: KindInfo,
        source: Arc<dyn Source>,
        hub: Arc<Hub>,
        epoch: u64,
        config: Arc<EngineConfig>,
        limiter: Arc<Semaphore>,
    ) -> Self {
        Engine {
            cluster,
            id: kind.id(),
            store: Store::new(kind.namespaced).with_kind(&kind),
            held: None,
            kind,
            namespace: None,
            scope: None,
            source,
            hub,
            epoch,
            watch_retry: Backoff::between(config.poll_interval, config.denied_retry),
            denied_wait: Backoff::between(config.denied_wait_min, config.denied_retry),
            watch_denials: 0,
            parent: None,
            merging: false,
            config,
            limiter,
            state: SyncState::Loading,
            feed: Feed::Watch,
            synced_once: false,
            dirty: true,
            synced_held: false,
            last_publish: None,
            denials: 0,
        }
    }

    /// Lets a namespaced kind fall back to listing namespace by namespace in `scope`.
    pub fn with_scope(mut self, scope: Option<Scope>) -> Self {
        if self.kind.namespaced {
            self.scope = scope;
        }
        self
    }

    /// Starts from what the hub was given for an outage: its state and its rows from before.
    pub fn resuming(mut self, resume: Option<super::hub::Resume>) -> Self {
        if let Some(resume) = resume {
            self.held = resume.rows.map(|rows| {
                Arc::new(KindSnapshot {
                    state: resume.state.clone(),
                    ..(*rows).clone()
                })
            });
            self.state = resume.state;
        }
        self
    }

    /// Lists and watches only `namespace` (one lane of a namespace-limited list merged into
    /// `parent`).
    fn in_namespace(mut self, namespace: String, parent: Arc<Hub>) -> Self {
        self.namespace = Some(namespace);
        self.scope = None;
        self.parent = Some(parent);
        self
    }

    /// Who reads this kind's rows: the subscribers of the hub, or of the merged list for a
    /// lane (whose own hub always has the merger listening).
    fn audience(&self) -> usize {
        self.parent.as_ref().unwrap_or(&self.hub).listeners()
    }

    pub async fn run(mut self, feed: Feed) {
        match feed {
            Feed::Watch => self.run_watch().await,
            Feed::Poll => {
                self.run_poll(false).await;
            }
        }
    }

    fn set_feed(&mut self, feed: Feed) {
        if self.feed != feed {
            self.feed = feed;
            self.hub.set_feed(self.epoch, feed);
            self.dirty = true;
        }
    }

    // --- publishing ----------------------------------------------------------------------

    fn set_state(&mut self, state: SyncState) {
        if state == SyncState::Synced {
            self.denials = 0;
            self.denied_wait.reset();
        }
        if self.state != state {
            self.state = state;
            self.dirty = true;
            self.synced_held = false;
            if self.restores_unread() {
                // The state and its rows in one step: whoever reads the lost connection, such as
                // a stop during the outage (`HubRegistry::keep_for_outage`), finds the rows.
                self.hub.publish(self.epoch, self.build_snapshot());
            } else {
                // Status displays read this even while nobody subscribes (no snapshot is built).
                self.hub.set_state(self.epoch, &self.state);
                self.forget_unread();
            }
        }
    }

    /// Whether this watch, which let its rows go while nobody read them, has lost its
    /// connection and so puts them back: a watch stopped during the outage leaves them for
    /// whoever opens the kind next (`HubRegistry::keep_for_outage`). No delete arrives
    /// meanwhile, so they pin nothing the store has let go. Back in any other state, they go
    /// again ([`Engine::forget_unread`]).
    fn restores_unread(&self) -> bool {
        !self.merging
            && self.audience() == 0
            && lost_connection(&self.state)
            && self.hub.is_unread()
    }

    /// Marks the rows as current. When that is news to a listener, the hub learns it from the
    /// next snapshot, at the usual deadline, so a status display never reports live ahead of
    /// the rows and a view gets no extra update.
    fn set_synced(&mut self) {
        self.held = None;
        if self.state != SyncState::Synced && self.audience() > 0 {
            self.state = SyncState::Synced;
            self.dirty = true;
            self.synced_held = true;
        }
        self.set_state(SyncState::Synced);
    }

    /// Tells the hub about a synced state held for a snapshot that will not be sent.
    fn report_held_synced(&mut self) {
        if std::mem::take(&mut self.synced_held) {
            self.hub.set_state(self.epoch, &self.state);
        }
    }

    /// Reports a relist of rows that were synced. Only that is errorless: a relist during an
    /// outage keeps the error on show. A synced state still held for its snapshot was never
    /// reported, so the trouble the hub last heard of still stands. The exception is a lane's
    /// refusal: its list has just worked, and a merged list leaves out the rows of a failed
    /// lane, so the lane reports a relist and its rows stay on show as not current.
    fn begin_relist(&mut self) {
        if !self.synced_once || self.state != SyncState::Synced {
            return;
        }
        if self.synced_held {
            let reported = self.hub.state();
            let still_stands = match reported {
                SyncState::Reconnecting { error: Some(_) } | SyncState::RetryingRefusal { .. } => {
                    true
                }
                SyncState::Failed { .. } => self.namespace.is_none(),
                _ => false,
            };
            if still_stands {
                self.state = reported;
                self.synced_held = false;
                return;
            }
        }
        self.set_state(SyncState::Reconnecting { error: None });
    }

    /// When the next snapshot is due: never while nobody listens or nothing changed. A held
    /// synced state stays due, so it is reported even if the last listener has left.
    fn deadline(&self) -> Option<Instant> {
        if !self.dirty || (self.audience() == 0 && !self.synced_held) {
            return None;
        }
        Some(match self.last_publish {
            Some(t) => t + self.config.publish_interval,
            None => Instant::now(),
        })
    }

    /// Answers one-off reads of the rows ([`Hub::peek`]) with a snapshot nobody keeps.
    fn answer_peeks(&self) {
        if !self.hub.has_peeks() {
            return;
        }
        self.hub.answer_peeks(self.epoch, || self.build_snapshot());
    }

    /// The rows now, in the current state: those held from before an outage until a list lands.
    fn build_snapshot(&self) -> KindSnapshot {
        match &self.held {
            Some(held) => KindSnapshot {
                state: self.state.clone(),
                feed: self.feed,
                ..(**held).clone()
            },
            None => self.store.snapshot(KindSnapshot {
                cluster: self.cluster.clone(),
                kind: self.id.clone(),
                state: self.state.clone(),
                feed: self.feed,
                ..Default::default()
            }),
        }
    }

    /// Sends a snapshot if someone listens; otherwise only a held state is recorded.
    fn publish(&mut self) {
        if self.send_snapshot() {
            self.synced_held = false;
        } else {
            self.report_held_synced();
            self.forget_unread();
        }
    }

    /// Lets go of the rows last published once nobody reads them (#143): this watch keeps its
    /// own store and publishes again when a subscriber arrives. A lane's readers are those of
    /// the merged list. Rows kept for an outage stay ([`Engine::restores_unread`]).
    fn forget_unread(&self) {
        if !self.merging && self.audience() == 0 && !lost_connection(&self.state) {
            self.hub.forget_rows(self.epoch);
        }
    }

    /// Builds and sends a snapshot. Returns whether the hub took one.
    fn send_snapshot(&mut self) -> bool {
        if self.audience() == 0 {
            return false;
        }
        let snapshot = self.build_snapshot();
        let sent = self.hub.publish(self.epoch, snapshot);
        self.dirty = false;
        self.last_publish = Some(Instant::now());
        sent
    }

    /// Awaits `fut` while publishing due snapshots. The deadline is checked first, so a burst
    /// of ready watch events cannot starve publishing.
    async fn wait<F: Future>(&mut self, fut: F) -> F::Output {
        let hub = self.hub.clone();
        tokio::pin!(fut);
        loop {
            let deadline = self.deadline();
            tokio::select! {
                biased;
                _ = sleep_until_opt(deadline) => self.publish(),
                _ = hub.wake.notified() => {
                    self.dirty = true;
                    if self.audience() > 0 && self.hub.is_unread() {
                        // A subscriber waits for rows let go: no publish interval to wait out.
                        self.last_publish = None;
                    }
                    self.answer_peeks();
                    self.forget_unread();
                }
                out = &mut fut => return out,
            }
        }
    }

    async fn pause(&mut self, delay: Duration) {
        self.wait(sleep(delay)).await;
    }

    /// Waits for one of the cluster's list slots. A kind someone has open skips the queue, so
    /// the visible list does not wait behind the All-mode bulk after activation.
    async fn list_slot(&mut self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let limiter = self.limiter.clone();
        let hub = self.hub.clone();
        let acquire = limiter.acquire_owned();
        tokio::pin!(acquire);
        loop {
            if self.audience() > 0 {
                return None;
            }
            // This wait runs no publish deadline, and nobody is left to send a snapshot to.
            self.report_held_synced();
            tokio::select! {
                permit = &mut acquire => return permit.ok(),
                // A subscriber arrived: check again, and publish what was held back.
                _ = hub.wake.notified() => {
                    self.dirty = true;
                    self.publish();
                    self.answer_peeks();
                }
            }
        }
    }

    /// Whether the next 403 or 404 is to be believed: enough of them came in a row.
    fn denial_is_final(&self) -> bool {
        self.denials >= self.config.transient_denials
    }

    /// Shows the error and waits before the next attempt. A 403 or 404 is retried soon a few
    /// times (it can be transient), then less and less often, up to every `denied_retry`.
    async fn fail(&mut self, error: FetchError, backoff: &mut Backoff) {
        tracing::debug!(cluster = %self.cluster, kind = %self.id, namespace = ?self.namespace,
            error = %sync_error_text(error.message()), "watch error");
        let delay = match refusal_of(&error) {
            Some((m, cause)) => {
                let final_ = self.denial_is_final();
                self.denials += 1;
                if final_ {
                    self.set_state(SyncState::Failed {
                        error: sync_error_text(m),
                        cause: Some(cause),
                    });
                    self.denied_wait.next()
                } else {
                    self.set_state(SyncState::RetryingRefusal {
                        error: sync_error_text(m),
                        cause: Some(cause),
                    });
                    let n = self.denials.saturating_sub(1).min(8);
                    jittered(self.config.denied_backoff_min * 2u32.pow(n))
                }
            }
            None => {
                self.set_state(SyncState::Reconnecting {
                    error: Some(sync_error_text(&error.to_string())),
                });
                backoff.next()
            }
        };
        self.pause(delay).await;
    }

    /// A watch was refused (403/404), when opened or inside the stream. A few refusals in a
    /// row are retried soon; then the kind is polled, and the watch tried again now and then.
    /// Returns the resource version to watch from next, or `None` when the task should end.
    async fn watch_refused(&mut self, error: FetchError, retrying: bool) -> Option<Option<String>> {
        if !retrying && self.watch_denials < self.config.transient_denials {
            self.watch_denials += 1;
            let text = sync_error_text(&error.to_string());
            self.set_state(match refusal_of(&error) {
                Some((_, cause)) => SyncState::RetryingRefusal {
                    error: text,
                    cause: Some(cause),
                },
                None => SyncState::Reconnecting { error: Some(text) },
            });
            let n = self.watch_denials.saturating_sub(1).min(8);
            self.pause(jittered(self.config.denied_backoff_min * 2u32.pow(n)))
                .await;
            return Some(None);
        }
        self.run_poll(true).await.map(Some)
    }

    // --- list + watch --------------------------------------------------------------------

    async fn run_watch(&mut self) {
        let mut backoff = Backoff::new(&self.config);
        // Grows across relists caused by 410s and resets only once a watch has proven healthy,
        // so a kind whose list outlasts the server's watch window cannot relist in a tight loop.
        let mut relist_backoff = Backoff::new(&self.config);
        let mut expiries = 0u32;
        // Set while trying a watch that was refused before: one refusal goes back to polling.
        let mut retrying_watch = false;
        'sync: loop {
            // Before the backoff: a synced state held for its snapshot must not be published
            // during it, since the watch that followed that list has already failed.
            self.begin_relist();
            if expiries > 1 {
                let delay = relist_backoff.next();
                self.pause(delay).await;
            }
            let (mut rv, mut stream) = match self.initial_sync().await {
                Ok(synced) => synced,
                Err(FetchError::Expired(_)) => {
                    // A continue token expired mid-list.
                    expiries += 1;
                    continue 'sync;
                }
                Err(FetchError::Denied(reason))
                    if self.denial_is_final() && self.scope.is_some() =>
                {
                    // Not in all namespaces: list namespace by namespace until the
                    // all-namespaces list works again.
                    if !self.fallback(reason, Feed::Watch).await {
                        return;
                    }
                    continue 'sync;
                }
                Err(e) => {
                    self.fail(e, &mut backoff).await;
                    continue 'sync;
                }
            };
            self.synced_once = true;
            self.set_synced();
            backoff.reset();
            loop {
                let from_initial = stream.is_some();
                let mut events = match stream.take() {
                    Some(s) => s,
                    None => {
                        let fut = self.source.watch(
                            &self.kind,
                            self.namespace.as_deref(),
                            WatchRequest {
                                resource_version: rv.clone(),
                                initial_events: false,
                                timeout_secs: self.config.watch_timeout_secs,
                            },
                        );
                        match self.wait(request(fut)).await {
                            Ok(s) => s,
                            Err(FetchError::Expired(_)) => {
                                expiries += 1;
                                continue 'sync;
                            }
                            Err(FetchError::MethodNotAllowed(_)) => {
                                // The API cannot watch at all: poll for good.
                                self.run_poll(false).await;
                                return;
                            }
                            Err(e @ (FetchError::Denied(_) | FetchError::NotFound(_))) => {
                                // Listing works but watching is refused: retry soon a few
                                // times, then poll and try the watch again now and then.
                                match self.watch_refused(e, retrying_watch).await {
                                    Some(Some(polled)) => {
                                        rv = polled;
                                        retrying_watch = true;
                                    }
                                    Some(None) => {}
                                    None => return,
                                }
                                continue;
                            }
                            Err(e) => {
                                self.fail(e, &mut backoff).await;
                                continue;
                            }
                        }
                    }
                };
                // The watch resumed from a known resource version: the rows are current again.
                // A 200 can still carry an immediate ERROR event. Only progress or a
                // stable stream clears consecutive watch refusals.
                if self.watch_denials == 0 {
                    self.set_feed(Feed::Watch);
                    self.set_synced();
                }
                let started = Instant::now();
                let end = self.consume(&mut events, &mut rv, false).await;
                let stable_secs = (self.config.watch_timeout_secs / 2).clamp(1, 30);
                let healthy = started.elapsed() >= Duration::from_secs(stable_secs.into());
                if healthy {
                    self.watch_denials = 0;
                }
                if self.watch_denials == 0 {
                    retrying_watch = false;
                }
                match end {
                    StreamEnd::Closed { events } => {
                        if healthy || events > 0 {
                            expiries = 0;
                            relist_backoff.reset();
                            backoff.reset();
                            self.watch_retry.reset();
                        } else if !from_initial {
                            // A completed initial list can resume from its bookmark,
                            // but must not reset backoff for repeatedly empty resumes.
                            // A proxy can accept every watch and immediately close it.
                            self.fail(
                                FetchError::Other("the watch closed without progress".into()),
                                &mut relist_backoff,
                            )
                            .await;
                            continue 'sync;
                        }
                    }
                    StreamEnd::Expired => {
                        if healthy {
                            expiries = 0;
                            relist_backoff.reset();
                        }
                        expiries += 1;
                        continue 'sync;
                    }
                    StreamEnd::Failed(e @ (FetchError::Denied(_) | FetchError::NotFound(_))) => {
                        match self.watch_refused(e, retrying_watch).await {
                            Some(Some(polled)) => {
                                rv = polled;
                                retrying_watch = true;
                            }
                            Some(None) => {}
                            None => return,
                        }
                    }
                    StreamEnd::Failed(e) => self.fail(e, &mut backoff).await,
                    StreamEnd::InitialEnd => {}
                }
            }
        }
    }

    /// Lists everything and returns the resource version to watch from, plus the stream to keep
    /// reading when the list was a streaming list.
    async fn initial_sync(&mut self) -> Result<(String, Option<EventStream>), FetchError> {
        let _permit = self.list_slot().await;
        if self.source.streaming_lists() {
            match self.streaming_list().await {
                Ok((rv, stream)) => return Ok((rv, Some(stream))),
                Err(FetchError::Invalid(m)) => {
                    // Only a rejection of the streaming parameters turns them off for the
                    // cluster; another 400 (one API's quirk) only skips them this time.
                    if is_streaming_rejection(&m) {
                        tracing::info!(cluster = %self.cluster, kind = %self.id,
                            error = %sync_error_text(&m),
                            "streaming lists rejected; using list and watch");
                        self.source.disable_streaming_lists();
                    }
                }
                // The watch verb may be refused where list is allowed.
                Err(FetchError::Denied(_) | FetchError::MethodNotAllowed(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.list_all().await.map(|rv| (rv, None))
    }

    async fn streaming_list(&mut self) -> Result<(String, EventStream), FetchError> {
        let fut = self.source.watch(
            &self.kind,
            self.namespace.as_deref(),
            WatchRequest {
                resource_version: String::new(),
                initial_events: true,
                timeout_secs: self.config.watch_timeout_secs,
            },
        );
        let mut stream = self.wait(request(fut)).await?;
        self.store.begin_resync();
        let mut rv = String::new();
        let result = match self.consume(&mut stream, &mut rv, true).await {
            StreamEnd::InitialEnd => {
                self.finish_resync();
                if !self.store.has_layout() {
                    // An empty collection: no event carried the column definitions. One list
                    // of one row brings them, so even an empty list shows the right columns.
                    let fut =
                        self.source
                            .list(&self.kind, self.namespace.as_deref(), Some(1), None);
                    if let Ok(page) = self.wait(request(fut)).await {
                        // Nothing is visible yet, so this never asks for a relist.
                        let _ = self.store.learn_columns(&page);
                    }
                }
                return Ok((rv, stream));
            }
            StreamEnd::Closed { .. } => Err(FetchError::Other(
                "the watch ended before the initial list was complete".into(),
            )),
            StreamEnd::Expired => Err(FetchError::Expired("expired".into())),
            StreamEnd::Failed(e) => Err(e),
        };
        self.store.abandon_resync();
        result
    }

    /// A paginated list. Returns its resource version.
    async fn list_all(&mut self) -> Result<String, FetchError> {
        self.store.begin_resync();
        let mut token = None;
        loop {
            let fut = self.source.list(
                &self.kind,
                self.namespace.as_deref(),
                Some(self.config.page_size),
                token.take(),
            );
            let page = match self.wait(request(fut)).await {
                Ok(p) => p,
                Err(e) => {
                    self.store.abandon_resync();
                    return Err(e);
                }
            };
            let rv = page.metadata.resource_version.clone().unwrap_or_default();
            let next = page.metadata.continue_.clone().filter(|c| !c.is_empty());
            self.store.apply(page, false, unix_now());
            match next {
                Some(t) => token = Some(t),
                None => {
                    self.finish_resync();
                    return Ok(rv);
                }
            }
        }
    }

    fn finish_resync(&mut self) {
        self.store.finish_resync();
        if self.namespace.is_none() {
            // Listed across the whole cluster, whatever a namespace-limited list read before.
            self.hub
                .set_listed(self.epoch, None, self.store.len(), false);
        } else {
            self.hub.set_objects(self.epoch, self.store.len());
        }
        self.dirty = true;
    }

    async fn consume(
        &mut self,
        stream: &mut EventStream,
        rv: &mut String,
        initial: bool,
    ) -> StreamEnd {
        // Servers send a bookmark about every minute on an idle watch. Much longer silence means
        // a dead connection (laptop sleep, network change); resuming from the last version is
        // cheap, so do not wait for the server's own timeout.
        let stall = self.config.watch_stall;
        let mut events = 0;
        loop {
            let next = tokio::time::timeout(stall, stream.next());
            tokio::pin!(next);
            // After a refusal, give a 200 response time to deliver an in-band error.
            // Keep the original read and stall deadline for quiet, permitted watches.
            let result = if !initial && self.watch_denials > 0 {
                match self
                    .wait(tokio::time::timeout(Duration::from_secs(1), &mut next))
                    .await
                {
                    Ok(result) => result,
                    Err(_) => {
                        self.set_feed(Feed::Watch);
                        self.set_synced();
                        self.wait(next).await
                    }
                }
            } else {
                self.wait(next).await
            };
            let item = match result {
                Err(_) => return StreamEnd::Failed(FetchError::Other("the watch stalled".into())),
                Ok(None) => return StreamEnd::Closed { events },
                Ok(Some(item)) => item,
            };
            let event = match item {
                Ok(e) => e,
                Err(FetchError::Expired(_)) => return StreamEnd::Expired,
                Err(e) => return StreamEnd::Failed(e),
            };
            if matches!(
                event.ty,
                EventType::Added | EventType::Modified | EventType::Deleted | EventType::Bookmark
            ) {
                if !initial && self.watch_denials > 0 {
                    self.set_feed(Feed::Watch);
                    self.set_synced();
                }
                self.watch_denials = 0;
                events += 1;
            }
            let event_rv = event
                .object
                .metadata
                .resource_version
                .clone()
                .filter(|v| !v.is_empty());
            match event.ty {
                EventType::Added | EventType::Modified | EventType::Deleted => {
                    if self.store.lacks_columns_for(&event.object) {
                        // Relisting brings the definitions with the rows.
                        return StreamEnd::Expired;
                    }
                    if let Some(v) = event_rv {
                        *rv = v;
                    }
                    let delete = event.ty == EventType::Deleted;
                    let before = self.store.len();
                    let applied = self.store.apply(event.object, delete, unix_now());
                    let objects = self.store.len();
                    if before != objects {
                        self.hub.set_objects(self.epoch, objects);
                    }
                    if applied.changed {
                        self.dirty = true;
                    }
                    if applied.relayout {
                        // New column definitions (an edited CRD): the stored rows' cells
                        // follow the old ones. Relist so every row matches.
                        return StreamEnd::Expired;
                    }
                }
                // Detected by type only: a bookmark's single row is fake.
                EventType::Bookmark => {
                    if self.store.learn_columns(&event.object) {
                        // New column definitions before any row event (an edited CRD's
                        // printer columns, first event of a resumed watch): relist.
                        return StreamEnd::Expired;
                    }
                    if let Some(v) = event_rv {
                        *rv = v;
                    }
                    if initial && event.object.is_initial_events_end() {
                        return StreamEnd::InitialEnd;
                    }
                }
                EventType::Error => {
                    let o = &event.object;
                    return match FetchError::from_code(o.code.unwrap_or(0), o.status_message()) {
                        FetchError::Expired(_) => StreamEnd::Expired,
                        e => StreamEnd::Failed(e),
                    };
                }
                EventType::Unknown => {}
            }
        }
    }

    // --- polling -------------------------------------------------------------------------

    /// Lists on an interval. With `retry_watch`, returns the resource version of a successful
    /// list once it is time to try watching again (the watch was refused, maybe only for now).
    async fn run_poll(&mut self, retry_watch: bool) -> Option<String> {
        self.set_feed(Feed::Poll);
        let mut backoff = Backoff::new(&self.config);
        let retry_at = retry_watch.then(|| Instant::now() + self.watch_retry.next());
        loop {
            let permit = self.list_slot().await;
            let result = self.list_all().await;
            drop(permit);
            match result {
                Ok(rv) => {
                    backoff.reset();
                    self.set_synced();
                    if retry_at.is_some_and(|at| Instant::now() >= at) {
                        return Some(rv);
                    }
                    self.pause(jittered(self.config.poll_interval)).await;
                }
                Err(FetchError::Denied(reason))
                    if self.denial_is_final() && self.scope.is_some() =>
                {
                    // A cluster-wide watch refusal says nothing about a namespace Role.
                    let lanes = if retry_watch { Feed::Watch } else { Feed::Poll };
                    if !self.fallback(reason, lanes).await {
                        return None;
                    }
                }
                Err(e) => self.fail(e, &mut backoff).await,
            }
        }
    }

    // --- namespace by namespace ----------------------------------------------------------

    /// Keep the original feed mode when access requires one engine per namespace.
    async fn fallback(&mut self, reason: String, feed: Feed) -> bool {
        let original_feed = self.feed;
        self.merging = true;
        let restored = self.run_namespaced(reason, feed).await;
        self.merging = false;
        if restored {
            self.store = Store::new(self.kind.namespaced).with_kind(&self.kind);
            self.denials = 0;
            self.set_feed(original_feed);
            self.set_state(SyncState::Loading);
            self.hub.set_objects(self.epoch, 0);
        }
        restored
    }

    /// Lists and watches the kind in each namespace of the scope, one lane (an engine of its
    /// own) per namespace, and publishes the lanes' rows merged into one list. Follows the
    /// scope as it changes, and tries the all-namespaces list again now and then (the refusal
    /// may have been transient, or the user got more rights). Returns `true` when that list
    /// works again; lanes stop when this returns or the task stops.
    async fn run_namespaced(&mut self, reason: String, feed: Feed) -> bool {
        let cause = RefusalCause::Denied;
        let Some(mut scope) = self.scope.clone() else {
            return false;
        };
        // Rows from before an outage stay, per namespace, until that namespace's lane answers.
        let mut held = self.held.take().map(HeldLanes::new);
        tracing::info!(cluster = %self.cluster, kind = %self.id,
            "not allowed in all namespaces; listing namespace by namespace");
        let reason = sync_error_text(&reason);
        self.store = Store::new(true).with_kind(&self.kind);
        let changed = Arc::new(Notify::new());
        let mut lanes: BTreeMap<String, Lane> = BTreeMap::new();
        let mut published: Option<Instant> = None;
        let mut recheck =
            Backoff::between(self.config.denied_wait_min * 6, self.config.denied_retry);
        let mut recheck_at = Instant::now() + recheck.next();
        loop {
            let (wanted, unlisted) = lane_scope(&scope.borrow_and_update());
            lanes.retain(|ns, _| wanted.contains(ns));
            for ns in wanted.iter() {
                if !lanes.contains_key(ns) {
                    let lane = self.start_lane(ns.clone(), changed.clone(), feed);
                    lanes.insert(ns.clone(), lane);
                }
            }
            // Rows are merged only for subscribers; status displays need the state alone.
            let listening = self.hub.listeners() > 0;
            if let Some(waiting) = held.as_mut() {
                waiting.settle(&lanes);
            }
            held.take_if(|waiting| waiting.is_settled());
            let merged = merge_lanes(
                &lanes,
                &reason,
                cause,
                self.kind.namespaced,
                listening,
                None,
            );
            let merged = with_unlisted(merged, unlisted);
            // Every lane has listed, so nothing from before the outage may stand beside them.
            held.take_if(|_| merged.state.is_current());
            let merged = match &held {
                Some(waiting) => waiting.over(merged, listening),
                None => merged,
            };
            let state = merged.state.clone();
            // Read counts after the lane states, so a lane that has synced has recorded its list.
            let limit: Vec<String> = lanes.keys().cloned().collect();
            let (objects, ever_had) = lanes_count(&lanes);
            self.hub
                .set_listed(self.epoch, Some(&limit), objects, ever_had);
            if !listening {
                // Before the state, so whoever reads a lost connection finds its rows.
                self.unread_namespaced(&lanes, &reason, cause, unlisted, held.as_ref(), &state);
            }
            // For a subscriber, synced is reported by the snapshot that carries the merged rows.
            if !listening || state != SyncState::Synced {
                self.set_state(state.clone());
            }
            self.set_feed(merged.feed);
            if self.hub.has_peeks() {
                self.answer_namespaced_peeks(&lanes, &reason, cause, unlisted, held.as_ref())
                    .await;
            }
            // Built from a lane that let its rows go: a subscriber waits for that lane, which
            // publishes when woken.
            if listening && !merged.stand_in {
                // At most one snapshot per interval, however many lanes change.
                if let Some(at) = published {
                    let due = at + self.config.publish_interval;
                    if Instant::now() < due {
                        sleep_until(due).await;
                        continue;
                    }
                }
                let snapshot = KindSnapshot {
                    cluster: self.cluster.clone(),
                    kind: self.id.clone(),
                    ..merged
                };
                self.hub.publish(self.epoch, snapshot);
                self.set_state(state);
                published = Some(Instant::now());
            }
            tokio::select! {
                _ = changed.notified() => {}
                _ = self.hub.wake.notified() => {
                    // A subscriber arrived: the lanes publish the rows they held back.
                    for lane in lanes.values() {
                        lane.hub.wake.notify_one();
                    }
                }
                res = scope.changed() => if res.is_err() {
                    // The cluster's watches are going away.
                    return false;
                },
                _ = sleep_until(recheck_at) => {
                    let fut = self.source.list(&self.kind, None, Some(1), None);
                    match request(fut).await {
                        Ok(_) => {
                            tracing::info!(cluster = %self.cluster, kind = %self.id,
                                "allowed in all namespaces again");
                            return true;
                        }
                        Err(_) => recheck_at = Instant::now() + recheck.next(),
                    }
                }
            }
        }
    }

    /// The merged rows while nobody reads them: let go (#143), as the lanes let go of theirs,
    /// unless the list lost its connection; then they are merged from what the lanes put back,
    /// like a single watch's ([`Engine::restores_unread`]). Only every lane's rows make the
    /// list: while one lane still stands in for its rows, the merged rows stay let go.
    fn unread_namespaced(
        &self,
        lanes: &BTreeMap<String, Lane>,
        reason: &str,
        cause: RefusalCause,
        unlisted: usize,
        held: Option<&HeldLanes>,
        state: &SyncState,
    ) {
        if !lost_connection(state) {
            self.hub.forget_rows(self.epoch);
            return;
        }
        let merged = with_unlisted(
            merge_lanes(lanes, reason, cause, self.kind.namespaced, true, None),
            unlisted,
        );
        if merged.stand_in {
            self.hub.forget_rows(self.epoch);
            return;
        }
        let merged = match held {
            Some(waiting) => waiting.over(merged, true),
            None => merged,
        };
        self.hub.publish(
            self.epoch,
            KindSnapshot {
                cluster: self.cluster.clone(),
                kind: self.id.clone(),
                state: state.clone(),
                ..merged
            },
        );
    }

    /// Answers one-off reads of the merged rows ([`Hub::peek`]). The lanes publish only while
    /// the merged list has subscribers, so each lane is asked for its current rows the same
    /// way, and the answers are merged. Nothing is published and the state is not touched: a
    /// read must not change what status displays show. While it waits for the lanes (at most
    /// [`LANE_PEEK_WAIT`]), this task follows no scope change and publishes nothing; the lanes
    /// keep watching meanwhile.
    async fn answer_namespaced_peeks(
        &self,
        lanes: &BTreeMap<String, Lane>,
        reason: &str,
        cause: RefusalCause,
        unlisted: usize,
        held: Option<&HeldLanes>,
    ) {
        let asked: Vec<(String, oneshot::Receiver<Arc<KindSnapshot>>)> = lanes
            .iter()
            .map(|(ns, lane)| (ns.clone(), lane.hub.peek()))
            .collect();
        let deadline = Instant::now() + LANE_PEEK_WAIT;
        let mut answers = HashMap::new();
        for (ns, rx) in asked {
            if let Ok(Ok(snapshot)) = tokio::time::timeout_at(deadline, rx).await {
                answers.insert(ns, snapshot);
            }
        }
        let merged = merge_lanes(
            lanes,
            reason,
            cause,
            self.kind.namespaced,
            true,
            Some(&answers),
        );
        let merged = with_unlisted(merged, unlisted);
        let merged = match held {
            Some(waiting) if !merged.state.is_current() => waiting.over(merged, true),
            _ => merged,
        };
        self.hub.answer_peeks(self.epoch, || KindSnapshot {
            cluster: self.cluster.clone(),
            kind: self.id.clone(),
            ..merged
        });
    }

    fn start_lane(&self, namespace: String, changed: Arc<Notify>, feed: Feed) -> Lane {
        let hub = Arc::new(super::hub::Hub::child(
            self.cluster.clone(),
            self.id.clone(),
            changed,
        ));
        let rx = hub.subscribe();
        let mut loading =
            KindSnapshot::empty(self.cluster.clone(), self.id.clone(), SyncState::Loading);
        loading.namespaced = true;
        loading.feed = feed;
        let epoch = hub.take_over(loading);
        let engine = Engine::new(
            self.cluster.clone(),
            self.kind.clone(),
            self.source.clone(),
            hub.clone(),
            epoch,
            self.config.clone(),
            self.limiter.clone(),
        )
        .in_namespace(namespace, self.hub.clone());
        Lane {
            task: tokio::spawn(engine.run(feed)),
            hub,
            rx,
        }
    }
}

/// One namespace of a namespace-limited list. Stops its task when dropped.
struct Lane {
    task: JoinHandle<()>,
    hub: Arc<Hub>,
    rx: watch::Receiver<Arc<KindSnapshot>>,
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Rows from before an outage for a list that turned out to be namespace-limited: each
/// namespace's stay until its lane lists or is refused for good, or leaves the scope.
struct HeldLanes {
    /// Its state is the outage's.
    snapshot: Arc<KindSnapshot>,
    waiting: HashSet<String>,
}

impl HeldLanes {
    fn new(snapshot: Arc<KindSnapshot>) -> Self {
        let waiting = snapshot
            .rows
            .iter()
            .filter_map(|row| row.namespace.as_deref().map(str::to_owned))
            .collect();
        HeldLanes { snapshot, waiting }
    }

    fn settle(&mut self, lanes: &BTreeMap<String, Lane>) {
        self.waiting.retain(|ns| {
            lanes.get(ns).is_some_and(|lane| {
                !matches!(
                    lane.hub.state(),
                    SyncState::Synced | SyncState::Failed { .. }
                )
            })
        });
    }

    fn is_settled(&self) -> bool {
        self.waiting.is_empty()
    }

    /// `merged`, not current, with the rows of the namespaces still waiting. Rows built for other
    /// columns are left out, so cells always fit the columns.
    fn over(&self, mut merged: KindSnapshot, with_rows: bool) -> KindSnapshot {
        if merged.state == SyncState::Loading {
            merged.state = self.snapshot.state.clone();
        }
        if !with_rows {
            return merged;
        }
        if merged.rows.is_empty() {
            merged.columns = self.snapshot.columns.clone();
            merged.format = self.snapshot.format;
        } else if merged.columns != self.snapshot.columns {
            return merged;
        }
        // Both lists are sorted by namespace, so each namespace kept goes in as one block and
        // nothing is sorted again.
        for ns in &self.waiting {
            let at = merged.namespace_range(ns);
            if at.is_empty() {
                let kept = &self.snapshot.rows[self.snapshot.namespace_range(ns)];
                merged.rows.splice(at, kept.iter().cloned());
            }
        }
        merged
    }
}

/// Whether `state` is a lost connection, whose rows stay on show, marked stale, until it is
/// back (`HubRegistry::keep_for_outage`).
fn lost_connection(state: &SyncState) -> bool {
    matches!(state, SyncState::Reconnecting { error: Some(_) })
}

/// How long a namespace-limited list waits for its lanes' rows to answer a one-off read.
const LANE_PEEK_WAIT: Duration = Duration::from_millis(250);

/// The most namespaces a namespace-limited list lists one by one. Each is a watch and a store
/// of its own, so a scope of every namespace of a big cluster would otherwise start hundreds;
/// past this, the list says how many it left out ([`NamespaceLimit::unlisted`]), and picking
/// namespaces in the namespace filter lists those instead.
pub(crate) const MAX_LANES: usize = 100;

/// The namespaces of `scope` that get a lane: the first [`MAX_LANES`] by name. Also how many
/// were left out.
pub(crate) fn lane_scope(scope: &[String]) -> (Vec<String>, usize) {
    let mut names: Vec<String> = scope.to_vec();
    names.sort();
    names.dedup();
    let unlisted = names.len().saturating_sub(MAX_LANES);
    names.truncate(MAX_LANES);
    (names, unlisted)
}

/// `merged`, saying how many namespaces of the scope have no lane.
fn with_unlisted(mut merged: KindSnapshot, unlisted: usize) -> KindSnapshot {
    if unlisted > 0
        && let Some(limit) = merged.limited_to.as_mut()
    {
        Arc::make_mut(limit).unlisted = unlisted;
    }
    merged
}

/// The lanes' live objects summed, and whether any lane held an object since it started: a lane
/// whose only object came and went before the merger read it still makes the kind used. Every
/// lane reads a namespace of the current scope, so its history belongs to that scope.
fn lanes_count(lanes: &BTreeMap<String, Lane>) -> (usize, bool) {
    lanes
        .values()
        .fold((0, false), |(objects, ever_had), lane| {
            let count = lane.hub.object_count();
            (objects + count.objects, ever_had || count.ever_had)
        })
}

/// The lanes' latest snapshots as one list, in namespace order (lanes are keyed by namespace and
/// each lane's rows are sorted by name, so concatenating keeps the snapshot order).
///
/// Lanes whose list was refused are left out and named in the limit. The state is the least
/// ready of the other lanes; with no lane left, the list failed, and says how to pick
/// namespaces.
///
/// `answers`: the lanes' rows as they answered a one-off read, used instead of their published
/// snapshots (a lane missing from them counts by its state alone).
fn merge_lanes(
    lanes: &BTreeMap<String, Lane>,
    reason: &str,
    refusal: RefusalCause,
    namespaced: bool,
    with_rows: bool,
    answers: Option<&HashMap<String, Arc<KindSnapshot>>>,
) -> KindSnapshot {
    struct View<'a> {
        ns: &'a String,
        /// The latest snapshot: rows and columns (set only `with_rows`).
        snap: Option<Arc<KindSnapshot>>,
        /// From the snapshot, or from the hub (current even while the lane publishes no
        /// snapshots) when rows are not merged.
        state: SyncState,
        feed: Feed,
        /// The revision of the lane's rows merged in.
        revision: u64,
        /// Whether the lane's snapshot only stood in for rows it let go.
        stand_in: bool,
    }
    let views: Vec<View> = lanes
        .iter()
        .map(|(ns, lane)| {
            // With rows, the state that came with them, so they agree; without, the hub's.
            let snap = match answers {
                Some(answers) => answers.get(ns).cloned(),
                None => with_rows.then(|| lane.rx.borrow().clone()),
            };
            // A lane that let its rows go counts by its state alone, and the list lacks its rows.
            let (snap, stand_in) = match snap {
                Some(s) if s.stand_in => (None, true),
                other => (other, false),
            };
            let (state, feed) = match &snap {
                Some(s) => (s.state.clone(), s.feed),
                None => (lane.hub.state(), lane.hub.feed()),
            };
            let revision = match &snap {
                Some(s) => s.revision,
                None => lane.rx.borrow().revision,
            };
            View {
                ns,
                snap,
                stand_in,
                state,
                feed,
                revision,
            }
        })
        .collect();
    let (denied, open): (Vec<&View>, Vec<&View>) = views
        .iter()
        .partition(|v| matches!(v.state, SyncState::Failed { .. }));
    // Columns from the first lane that knows them; a lane whose columns differ (mid-relist
    // after a CRD edit) waits until it matches, so cells always fit the columns.
    let snaps: Vec<&Arc<KindSnapshot>> = open.iter().filter_map(|v| v.snap.as_ref()).collect();
    let columns: Option<Arc<[Column]>> = snaps
        .iter()
        .find(|s| !s.columns.is_empty() && s.format == ListFormat::Table)
        .or_else(|| snaps.iter().find(|s| !s.columns.is_empty()))
        .map(|s| s.columns.clone());
    let mut rows = Vec::new();
    let mut format = ListFormat::default();
    let mut lagging = false;
    let merged: Vec<bool> = open
        .iter()
        .map(|v| match (&v.snap, &columns) {
            (Some(s), Some(columns)) => {
                let fits = Arc::ptr_eq(&s.columns, columns) || *s.columns == **columns;
                if fits {
                    rows.extend(s.rows.iter().cloned());
                    format = s.format;
                } else if !s.rows.is_empty() {
                    lagging = true;
                }
                fits && v.state.is_current()
            }
            _ => false,
        })
        .collect();
    let state = if open.is_empty() {
        SyncState::Failed {
            error: match denied.first() {
                Some(v) => match &v.state {
                    SyncState::Failed { error, .. } => error.clone(),
                    _ => reason.to_owned(),
                },
                None => format!(
                    "{reason}. Pick the namespaces you may use in the namespace filter to list \
                     them one by one."
                ),
            },
            cause: if denied.is_empty() {
                Some(refusal)
            } else {
                shared_cause(denied.iter().map(|v| &v.state))
            },
        }
    } else if let Some(state) = most_troubled(open.iter().map(|v| &v.state)) {
        match state {
            // The message of the most useful lane, the cause of them all.
            SyncState::RetryingRefusal { error, .. } => SyncState::RetryingRefusal {
                error: error.clone(),
                cause: shared_cause(views.iter().map(|v| &v.state)),
            },
            other => other.clone(),
        }
    } else if open
        .iter()
        .any(|v| v.state == SyncState::Loading || v.state == SyncState::Idle)
    {
        SyncState::Loading
    } else if lagging {
        SyncState::Reconnecting { error: None }
    } else {
        SyncState::Synced
    };
    let feed = if open.iter().any(|v| v.feed == Feed::Poll) {
        Feed::Poll
    } else {
        Feed::Watch
    };
    KindSnapshot {
        namespaced,
        columns: columns.unwrap_or_else(|| Arc::new([])),
        rows,
        state,
        format,
        feed,
        stand_in: open.iter().any(|v| v.stand_in),
        limited_to: Some(Arc::new(NamespaceLimit {
            listed: open.iter().map(|v| v.ns.clone()).collect(),
            denied: denied.iter().map(|v| v.ns.clone()).collect(),
            reason: reason.to_owned(),
            revisions: open.iter().map(|v| v.revision).collect(),
            current: merged,
            unlisted: 0,
        })),
        ..Default::default()
    }
}

/// The cause every refusal among `states` shares, retrying or settled. `None` when they differ.
fn shared_cause<'a>(states: impl Iterator<Item = &'a SyncState>) -> Option<RefusalCause> {
    let mut causes = states.filter_map(|state| match state {
        SyncState::Failed { cause, .. } | SyncState::RetryingRefusal { cause, .. } => Some(*cause),
        _ => None,
    });
    let first = causes.next()??;
    causes.all(|cause| cause == Some(first)).then_some(first)
}

/// The server's message and cause when `error` is a refusal (403 or 404).
fn refusal_of(error: &FetchError) -> Option<(&str, RefusalCause)> {
    match error {
        FetchError::Denied(m) => Some((m, RefusalCause::Denied)),
        FetchError::NotFound(m) => Some((m, RefusalCause::NotFound)),
        _ => None,
    }
}

/// The state a merged list reports for lanes that are retrying: a connection error first, so a
/// refusal in one namespace cannot hide it, then a refusal that is not a denial, then a relist,
/// then a denial. A denial ranks last so it cannot hide another lane's recovery, and is reported
/// only when no lane is reconnecting and every refusing lane is denied.
pub(super) fn most_troubled<'a>(
    states: impl Iterator<Item = &'a SyncState>,
) -> Option<&'a SyncState> {
    states
        .filter_map(|state| match state {
            SyncState::Reconnecting { error: Some(_) } => Some((0, state)),
            SyncState::RetryingRefusal {
                cause: Some(RefusalCause::Denied),
                ..
            } => Some((3, state)),
            SyncState::RetryingRefusal { .. } => Some((1, state)),
            SyncState::Reconnecting { error: None } => Some((2, state)),
            _ => None,
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, state)| state)
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// The most characters of a server's error text a [`SyncState`] carries.
const MAX_SYNC_ERROR_CHARS: usize = 200;

/// What a [`SyncState`] may say of an error: the first line of the text with values hidden
/// ([`redact::hide_server_values`]), cut to [`MAX_SYNC_ERROR_CHARS`]. Values are hidden in the
/// whole text first, so the cut cannot split one. Decisions about an error read the
/// [`FetchError`], never this text.
fn sync_error_text(raw: &str) -> String {
    redact::first_line(&redact::hide_server_values(raw), MAX_SYNC_ERROR_CHARS)
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Whether a 400/422 is the server refusing streaming lists (feature off or unknown).
fn is_streaming_rejection(message: &str) -> bool {
    ["sendInitialEvents", "resourceVersionMatch", "WatchList"]
        .iter()
        .any(|m| message.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{ColumnRole, ColumnType, Row};

    #[test]
    fn sync_error_text_is_one_clean_line() {
        let text = sync_error_text(
            "Forbidden: value \"abc123\" with Authorization: Bearer abcdefghijklmnop\rmore\nnext",
        );
        assert!(!text.contains("abc123"), "{text}");
        assert!(!text.contains("abcdefghijklmnop"), "{text}");
        assert!(!text.contains("next"), "{text}");
        assert!(!text.chars().any(char::is_control), "{text}");
        assert!(text.starts_with("Forbidden: value"), "{text}");
    }

    #[test]
    fn sync_error_text_is_capped_on_a_char_boundary() {
        for long in ["é".repeat(5000), "\"\"".repeat(500), "x ".repeat(5000)] {
            let text = sync_error_text(&long);
            assert!(text.chars().count() <= MAX_SYNC_ERROR_CHARS + 1, "{text}");
        }
    }

    #[test]
    fn sync_error_text_keeps_the_explanation_after_a_long_quoted_value() {
        let value = "v".repeat(500);
        let text = sync_error_text(&format!(
            "pods \"{value}\" is forbidden: missing permission"
        ));
        assert_eq!(text, "pods \"…\" is forbidden: missing permission");
    }

    #[test]
    fn sync_error_text_keeps_a_plain_message() {
        assert_eq!(sync_error_text("connection refused"), "connection refused");
    }

    fn lane(state: SyncState, rows: &[&str], columns: &Arc<[Column]>, ns: &str) -> Lane {
        let hub = super::super::hub::Hub::new("c".into(), KindId::pods());
        let rx = hub.subscribe();
        let snapshot = KindSnapshot {
            namespaced: true,
            columns: columns.clone(),
            rows: rows
                .iter()
                .map(|n| {
                    Arc::new(crate::table::Row {
                        uid: format!("{ns}/{n}").into(),
                        name: (*n).into(),
                        namespace: Some(ns.into()),
                        resource_version: "1".into(),
                        generation: None,
                        controller_owner: None,
                        created: None,
                        labels: Box::new([]),
                        cells: Box::new([crate::table::Cell::Name]),
                    })
                })
                .collect(),
            state,
            format: ListFormat::Table,
            // A revision of its own per namespace, as its store would give.
            revision: u64::from(ns.as_bytes()[0]),
            ..Default::default()
        };
        hub.take_over(snapshot);
        Lane {
            task: tokio::spawn(async {}),
            hub: Arc::new(hub),
            rx,
        }
    }

    // A lane whose only object was added and deleted before the merger read it still reports
    // that the kind was used.
    #[tokio::test]
    async fn lanes_count_keeps_an_object_that_came_and_went() {
        let cols = columns();
        let mut lanes = BTreeMap::new();
        lanes.insert("a".to_owned(), lane(SyncState::Synced, &[], &cols, "a"));
        lanes.insert("b".to_owned(), lane(SyncState::Synced, &[], &cols, "b"));
        assert_eq!(lanes_count(&lanes), (0, false));
        let a = lanes["a"].hub.clone();
        a.set_objects(1, 1);
        a.set_objects(1, 0);
        assert_eq!(lanes_count(&lanes), (0, true));
        lanes["b"].hub.set_objects(1, 2);
        assert_eq!(lanes_count(&lanes), (2, true));

        let parent = super::super::hub::Hub::new("c".into(), KindId::pods());
        let epoch = parent.take_over(KindSnapshot::empty(
            "c".into(),
            KindId::pods(),
            SyncState::Loading,
        ));
        lanes.remove("b");
        let limit = ["a".to_owned()];
        let (objects, ever_had) = lanes_count(&lanes);
        parent.set_listed(epoch, Some(&limit), objects, ever_had);
        let count = parent.object_count();
        assert_eq!((count.objects, count.ever_had), (0, true));
    }

    fn columns() -> Arc<[Column]> {
        Arc::new([Column {
            name: "Name".into(),
            ty: ColumnType::String,
            format: "name".into(),
            description: "".into(),
            priority: 0,
            role: ColumnRole::Name,
        }])
    }

    fn names(s: &KindSnapshot) -> Vec<&str> {
        s.rows.iter().map(|r| &*r.name).collect()
    }

    // A lane that let its rows go while nobody read the list makes the merge a stand-in, decided
    // from the very snapshot the merge copied: the lane publishing its rows again right after
    // the copy cannot make the merger send the merge without them. The lane counts by its
    // recorded state meanwhile, not as loading (#143).
    #[tokio::test]
    async fn a_merge_copied_from_a_lane_standing_in_is_a_stand_in() {
        let cols = columns();
        let mut lanes = BTreeMap::new();
        lanes.insert("a".to_owned(), lane(SyncState::Synced, &["x"], &cols, "a"));
        lanes.insert("b".to_owned(), lane(SyncState::Synced, &["y"], &cols, "b"));
        let b = lanes["b"].hub.clone();
        let rows = b.latest();
        let epoch = b.take_over(KindSnapshot {
            stand_in: true,
            ..KindSnapshot::empty("c".into(), KindId::pods(), SyncState::Loading)
        });
        b.set_state(epoch, &SyncState::Synced);

        let merged = merge_lanes(&lanes, "forbidden", RefusalCause::Denied, true, true, None);
        // The lane publishes its rows between the copy and the merger's check.
        assert!(b.publish(epoch, (*rows).clone()));
        assert!(merged.stand_in, "not published");
        assert_eq!(names(&merged), ["x"]);
        assert_eq!(merged.state, SyncState::Synced);

        let merged = merge_lanes(&lanes, "forbidden", RefusalCause::Denied, true, true, None);
        assert!(!merged.stand_in);
        assert_eq!(names(&merged), ["x", "y"]);
    }

    // covers UP-20, UP-21
    #[tokio::test]
    async fn lanes_merge_in_namespace_order_and_refused_ones_are_named() {
        let cols = columns();
        let mut lanes = BTreeMap::new();
        lanes.insert("b".to_owned(), lane(SyncState::Synced, &["y"], &cols, "b"));
        lanes.insert(
            "a".to_owned(),
            lane(SyncState::Synced, &["x", "z"], &cols, "a"),
        );
        lanes.insert(
            "c".to_owned(),
            lane(failed("no", RefusalCause::Denied), &[], &cols, "c"),
        );
        let merged = merge_lanes(&lanes, "forbidden", RefusalCause::Denied, true, true, None);
        assert_eq!(names(&merged), ["x", "z", "y"]);
        assert_eq!(merged.state, SyncState::Synced);
        let limit = merged.limited_to.unwrap();
        assert_eq!(
            (limit.listed.clone(), limit.denied.clone()),
            (vec!["a".to_owned(), "b".to_owned()], vec!["c".to_owned()])
        );
        // Each listed namespace says which of its lists was merged in.
        let lane_revision = |ns: &str| lanes[ns].rx.borrow().revision;
        assert_eq!(limit.revisions, [lane_revision("a"), lane_revision("b")]);
        assert_eq!(limit.revision_of("b"), Some(lane_revision("b")));
        assert_eq!(limit.revision_of("c"), None, "denied");

        // The least ready lane decides the state.
        lanes.insert("d".to_owned(), lane(SyncState::Loading, &[], &cols, "d"));
        assert_eq!(
            merge_lanes(&lanes, "forbidden", RefusalCause::Denied, true, true, None).state,
            SyncState::Loading
        );
    }

    // A lane that is reconnecting, or whose rows were left out for other columns, keeps its
    // revision but is not certified as current.
    #[tokio::test]
    async fn only_current_lanes_with_their_rows_merged_in_are_certified() {
        let cols = columns();
        let other: Arc<[Column]> = Arc::new([Column {
            name: "Other".into(),
            ..columns()[0].clone()
        }]);
        let mut lanes = BTreeMap::new();
        lanes.insert("a".to_owned(), lane(SyncState::Synced, &["x"], &cols, "a"));
        lanes.insert(
            "b".to_owned(),
            lane(SyncState::Reconnecting { error: None }, &["y"], &cols, "b"),
        );
        lanes.insert("c".to_owned(), lane(SyncState::Synced, &["z"], &other, "c"));
        let merged = merge_lanes(&lanes, "forbidden", RefusalCause::Denied, true, true, None);
        let limit = merged.limited_to.unwrap();
        assert_eq!(limit.listed, ["a", "b", "c"]);
        assert!(limit.is_current("a"));
        assert!(!limit.is_current("b"), "reconnecting");
        assert!(
            !limit.is_current("c"),
            "rows left out for different columns"
        );
        assert!(!limit.is_current("d"), "not listed");
    }

    // covers UP-27: a namespace's rows from before an outage stay until its own lane answers.
    #[tokio::test]
    async fn held_rows_wait_for_their_lane_and_leave_with_the_scope() {
        let cols = columns();
        let before = lane(SyncState::Synced, &["old-a"], &cols, "a");
        let mut rows = before.rx.borrow().rows.clone();
        rows.extend(
            lane(SyncState::Synced, &["old-b"], &cols, "b")
                .rx
                .borrow()
                .rows
                .iter()
                .cloned(),
        );
        rows.extend(
            lane(SyncState::Synced, &["old-c"], &cols, "c")
                .rx
                .borrow()
                .rows
                .iter()
                .cloned(),
        );
        let down = SyncState::Reconnecting {
            error: Some("dropped".into()),
        };
        let mut held = HeldLanes::new(Arc::new(KindSnapshot {
            columns: cols.clone(),
            rows,
            state: down.clone(),
            ..Default::default()
        }));

        // "a" has listed, "b" is refused for good, "c" has not answered; nothing is current.
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "a".to_owned(),
            lane(SyncState::Synced, &["new-a"], &cols, "a"),
        );
        lanes.insert(
            "b".to_owned(),
            lane(failed("no", RefusalCause::Denied), &[], &cols, "b"),
        );
        lanes.insert("c".to_owned(), lane(SyncState::Loading, &[], &cols, "c"));
        held.settle(&lanes);
        let merged = merge_lanes(&lanes, "forbidden", RefusalCause::Denied, true, true, None);
        let shown = held.over(merged, true);
        assert_eq!(names(&shown), ["new-a", "old-c"]);
        assert_eq!(shown.state, down, "never loading, never current");

        // "c" leaves the scope: nothing is left to hold.
        lanes.remove("c");
        held.settle(&lanes);
        assert!(held.is_settled());
    }

    /// Namespace, name and uid of each row, which sort as a snapshot's rows do.
    fn keys(rows: &[Arc<Row>]) -> Vec<(String, String, String)> {
        rows.iter()
            .map(|r| {
                (
                    r.namespace.as_deref().unwrap_or_default().to_owned(),
                    r.name.to_string(),
                    r.uid.to_string(),
                )
            })
            .collect()
    }

    // covers UP-21, UP-27: for every mix of lanes that have listed, hold no rows or still wait,
    // the merged list is what sorting the rows of the lanes and the held ones would give.
    #[tokio::test]
    async fn lanes_and_held_rows_merge_as_a_full_sort_would() {
        let cols = columns();
        let spaces = ["a", "b", "b-1", "c", "d"];
        let old: Vec<Lane> = spaces
            .iter()
            .map(|ns| lane(SyncState::Synced, &["new-2", "old-1", "old-2"], &cols, ns))
            .collect();
        let rows_of = |lane: &Lane| lane.rx.borrow().rows.clone();
        let lane_waits = |lane: &Lane| lane.hub.state() == SyncState::Loading;
        let snapshot = Arc::new(KindSnapshot {
            columns: cols.clone(),
            rows: old.iter().flat_map(rows_of).collect(),
            state: SyncState::Reconnecting {
                error: Some("dropped".into()),
            },
            ..Default::default()
        });
        for mix in 0..4_usize.pow(spaces.len() as u32) {
            let mut lanes = BTreeMap::new();
            let mut expected = Vec::new();
            for (i, ns) in spaces.into_iter().enumerate() {
                let next = match mix / 4_usize.pow(i as u32) % 4 {
                    // Listed: its own rows, and none of the held ones.
                    0 => lane(SyncState::Synced, &["new-1", "new-2"], &cols, ns),
                    // Reads rows already, though not current: its own rows win too.
                    1 => lane(
                        SyncState::Reconnecting { error: None },
                        &["new-3"],
                        &cols,
                        ns,
                    ),
                    // Listed, with nothing in it: the held rows are gone for good.
                    2 => lane(SyncState::Synced, &[], &cols, ns),
                    // Waits: the held rows stay.
                    _ => lane(SyncState::Loading, &[], &cols, ns),
                };
                let own = rows_of(&next);
                expected.extend(keys(if lane_waits(&next) {
                    &snapshot.rows[snapshot.namespace_range(ns)]
                } else {
                    &own
                }));
                lanes.insert(ns.to_owned(), next);
            }
            expected.sort();
            let mut held = HeldLanes::new(snapshot.clone());
            held.settle(&lanes);
            let merged = merge_lanes(&lanes, "forbidden", RefusalCause::Denied, true, true, None);
            let shown = held.over(merged, true);
            assert_eq!(keys(&shown.rows), expected, "mix {mix}");
        }
    }

    // covers UP-21
    #[tokio::test]
    async fn without_lanes_the_list_fails_and_says_how_to_pick_namespaces() {
        let merged = merge_lanes(
            &BTreeMap::new(),
            "forbidden",
            RefusalCause::Denied,
            true,
            true,
            None,
        );
        let SyncState::Failed { error, cause } = merged.state else {
            panic!("failed expected");
        };
        assert!(error.starts_with("forbidden") && error.contains("namespace filter"));
        assert_eq!(cause, Some(RefusalCause::Denied));
        assert!(merged.rows.is_empty());

        // The cause is the original refusal's, not an assumed denial.
        let merged = merge_lanes(
            &BTreeMap::new(),
            "not found",
            RefusalCause::NotFound,
            true,
            true,
            None,
        );
        assert!(matches!(
            merged.state,
            SyncState::Failed {
                cause: Some(RefusalCause::NotFound),
                ..
            }
        ));
    }

    fn failed(error: &str, cause: RefusalCause) -> SyncState {
        SyncState::Failed {
            error: error.into(),
            cause: Some(cause),
        }
    }

    fn retrying(error: &str, cause: RefusalCause) -> SyncState {
        SyncState::RetryingRefusal {
            error: error.into(),
            cause: Some(cause),
        }
    }

    fn merged_state(states: Vec<SyncState>) -> SyncState {
        let cols = columns();
        let lanes: BTreeMap<String, Lane> = states
            .into_iter()
            .zip(["a", "b", "c"])
            .map(|(state, ns)| (ns.to_owned(), lane(state, &[], &cols, ns)))
            .collect();
        merge_lanes(&lanes, "forbidden", RefusalCause::Denied, true, true, None).state
    }

    #[tokio::test]
    async fn a_loading_namespace_does_not_hide_a_disconnect() {
        let down = SyncState::Reconnecting {
            error: Some("offline".into()),
        };
        assert_eq!(merged_state(vec![SyncState::Loading, down.clone()]), down);
    }

    fn cause_of(state: &SyncState) -> Option<RefusalCause> {
        match state {
            SyncState::Failed { cause, .. } | SyncState::RetryingRefusal { cause, .. } => *cause,
            other => panic!("a refusal expected: {other:?}"),
        }
    }

    // covers UP-27
    #[tokio::test]
    async fn merged_lanes_report_denied_only_when_every_refused_lane_is_denied() {
        use RefusalCause::{Denied, NotFound};
        let all_denied = merged_state(vec![failed("x", Denied), failed("y", Denied)]);
        assert_eq!(cause_of(&all_denied), Some(Denied));
        let all_missing = merged_state(vec![failed("x", NotFound), failed("y", NotFound)]);
        assert_eq!(cause_of(&all_missing), Some(NotFound));
        // In either order: the first lane must not decide.
        for states in [
            vec![failed("x", Denied), failed("y", NotFound)],
            vec![failed("x", NotFound), failed("y", Denied)],
        ] {
            let mixed = merged_state(states);
            assert!(matches!(mixed, SyncState::Failed { .. }), "{mixed:?}");
            assert_eq!(cause_of(&mixed), None);
        }
    }

    // covers UP-27
    #[tokio::test]
    async fn merged_lanes_being_retried_do_not_claim_a_denial_for_a_missing_lane() {
        use RefusalCause::{Denied, NotFound};
        let all_denied = merged_state(vec![retrying("x", Denied), retrying("y", Denied)]);
        assert_eq!(cause_of(&all_denied), Some(Denied));
        // Mixed is `None` whichever lane comes first and whether a lane retries or has settled.
        for states in [
            vec![retrying("x", Denied), retrying("y", NotFound)],
            vec![retrying("x", NotFound), retrying("y", Denied)],
            vec![failed("x", NotFound), retrying("y", Denied)],
            vec![failed("x", Denied), retrying("y", NotFound)],
        ] {
            let mixed = merged_state(states);
            assert!(
                matches!(mixed, SyncState::RetryingRefusal { .. }),
                "{mixed:?}"
            );
            assert_eq!(cause_of(&mixed), None);
        }
        let same = merged_state(vec![failed("x", Denied), retrying("y", Denied)]);
        assert_eq!(cause_of(&same), Some(Denied));
    }

    // covers UP-27
    #[tokio::test]
    async fn a_relist_in_one_lane_is_not_hidden_by_a_denial_in_another() {
        use RefusalCause::{Denied, NotFound};
        let relist = SyncState::Reconnecting { error: None };
        for states in [
            vec![relist.clone(), retrying("x", Denied)],
            vec![retrying("x", Denied), relist.clone()],
        ] {
            assert_eq!(merged_state(states), relist);
        }
        // Other refusals already read as reconnecting and keep their error.
        let missing = merged_state(vec![relist.clone(), retrying("x", NotFound)]);
        assert_eq!(cause_of(&missing), Some(NotFound));
    }

    #[test]
    fn backoff_doubles_to_its_maximum_and_resets() {
        let mut b = Backoff::between(Duration::from_secs(1), Duration::from_secs(4));
        let first = b.next();
        assert!(first >= Duration::from_secs(1) && first < Duration::from_millis(1250));
        b.next();
        let third = b.next();
        assert!(third >= Duration::from_secs(4) && third < Duration::from_secs(5));
        assert!(b.next() < Duration::from_secs(5), "capped");
        b.reset();
        assert!(b.next() < Duration::from_millis(1250));
    }

    #[test]
    fn jitter_varies_even_on_a_microsecond_clock() {
        // A microsecond clock: every nanosecond reading is a multiple of 1000.
        let fractions: Vec<f64> = (1..=200u64).map(|us| jitter_fraction(us * 1000)).collect();
        assert!(fractions.iter().all(|f| (0.0..0.25).contains(f)));
        let distinct: std::collections::BTreeSet<u64> =
            fractions.iter().map(|f| f.to_bits()).collect();
        assert!(distinct.len() > 150, "{} distinct", distinct.len());
        assert!(fractions.iter().any(|f| *f < 0.05) && fractions.iter().any(|f| *f > 0.2));
    }

    #[test]
    fn jittered_adds_up_to_a_quarter_and_varies() {
        let base = Duration::from_millis(500);
        let delays: std::collections::BTreeSet<Duration> =
            (0..50).map(|_| jittered(base)).collect();
        assert!(
            delays.iter().all(|d| *d >= base && *d < base.mul_f64(1.25)),
            "{delays:?}"
        );
        assert!(delays.len() > 1, "{delays:?}");
    }

    #[test]
    fn the_same_clock_value_gets_different_keys() {
        let keys: std::collections::BTreeSet<u64> = (0..20).map(|_| keyed(42)).collect();
        assert!(keys.len() > 1, "{keys:?}");
    }

    #[test]
    fn backoffs_in_the_same_instant_get_different_jitter() {
        let delays: std::collections::BTreeSet<Duration> = (0..20)
            .map(|_| Backoff::between(Duration::from_secs(1), Duration::from_secs(4)).next())
            .collect();
        assert!(delays.len() > 1, "{delays:?}");
    }

    #[test]
    fn timing_overrides_only_the_retry_waits() {
        let timing = crate::handle::WatchTiming {
            backoff_min: Duration::from_millis(10),
            backoff_max: Duration::from_millis(50),
            denied_backoff_min: Duration::from_millis(10),
        };
        let config = EngineConfig::with_timing(&timing);
        assert_eq!(config.backoff_min, Duration::from_millis(10));
        assert_eq!(config.denied_backoff_min, Duration::from_millis(10));
        assert_eq!(config.page_size, EngineConfig::default().page_size);
        let default = EngineConfig::with_timing(&crate::handle::WatchTiming::default());
        assert_eq!(default.backoff_max, EngineConfig::default().backoff_max);
    }

    #[test]
    fn only_streaming_parameter_errors_turn_streaming_lists_off() {
        assert!(is_streaming_rejection(
            "unknown parameter sendInitialEvents"
        ));
        assert!(is_streaming_rejection("resourceVersionMatch is forbidden"));
        assert!(!is_streaming_rejection("field selector is not supported"));
    }
}
