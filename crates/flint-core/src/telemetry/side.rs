//! What a feed reads by polling rather than watching: Warning events, claims and pod usage.
//!
//! Each read reports its own state. A read that fails replaces what it held, so a list that can no
//! longer be read is never shown as if it were current.
//!
//! Each poll runs only while someone reads it ([`super::demand`]). Losing the last reader
//! cancels an unfinished read without publishing it. Completed reads stay one interval apart:
//! a first reader gets a read at once unless the last one is under an interval old. If nobody
//! reads it when an interval ends or a read is cancelled, the poll forgets what it read.
//! A later reader waits for a fresh read rather than seeing old values as current.

use std::collections::BTreeMap;
use std::sync::Arc;

use k8s_openapi::api::core::v1::{Event, PersistentVolumeClaim};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::Client;
use kube::api::{Api, ListParams};
use serde::de::DeserializeOwned;
use tokio::sync::{Semaphore, watch};

use super::demand::{SideDemand, SideNeed, wanted};
use super::feed::{PAGE_SIZE, failure_of, timed_out};
use super::objects::MAX_OBJECTS_PER_KIND;
use super::usage::{Bounded, read_pods};
use super::{CheckFailure, FailureCause, RequestGate, TelemetryTiming};
use crate::cluster::{SafeErrorText, Target};
use crate::metrics::{MetricsError, MetricsResult, NodeMetrics, PodMetrics, PodSample, Usage};

/// One poll of a list may take this many times [`TelemetryTiming::list_timeout`], waiting for its
/// turn included, however many pages the server answers with.
const POLL_BUDGET_PAGES: u32 = 4;

/// A list read apart from the watched kinds.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum SideRead<T> {
    /// No read has finished.
    #[default]
    Waiting,
    Current(Arc<[T]>),
    /// It holds more than [`MAX_OBJECTS_PER_KIND`] objects, so it is not counted in part.
    TooLarge,
    /// The last read failed.
    Failed(CheckFailure),
}

impl<T> SideRead<T> {
    /// The objects, only if the last read succeeded.
    pub fn current(&self) -> Option<&[T]> {
        match self {
            Self::Current(items) => Some(items),
            Self::Waiting | Self::TooLarge | Self::Failed(_) => None,
        }
    }
}

/// The newest usage by key, from `metrics.k8s.io`.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum UsageRead<K, V = Usage> {
    /// No poll has finished.
    #[default]
    Waiting,
    Current(Arc<BTreeMap<K, V>>),
    /// It holds more than [`MAX_OBJECTS_PER_KIND`] entries.
    TooLarge,
    /// The last poll failed. [`MetricsError::NotInstalled`] is the case for an install hint.
    Unavailable(MetricsError),
}

impl<K: Ord, V: Copy> UsageRead<K, V> {
    /// The usage of `key`, if the last poll succeeded and reported it.
    pub fn get(&self, key: &K) -> Option<V> {
        match self {
            Self::Current(usage) => usage.get(key).copied(),
            Self::Waiting | Self::TooLarge | Self::Unavailable(_) => None,
        }
    }

    fn of<T>(result: &MetricsResult<T>, entry: impl Fn(&T) -> (K, V)) -> Self {
        match result {
            Ok(list) if list.items.len() > MAX_OBJECTS_PER_KIND => Self::TooLarge,
            Ok(list) => Self::Current(Arc::new(list.items.iter().map(entry).collect())),
            Err(error) => Self::Unavailable(error.clone()),
        }
    }
}

/// A pod's namespace and name.
pub type PodKey = (String, String);

/// Everything a feed reads besides the watched kinds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SideReads {
    /// Warning events, as the dashboard's input takes them.
    pub warning_events: SideRead<Event>,
    /// Claims of every phase, as the dashboard's input takes them.
    pub pending_claims: SideRead<PersistentVolumeClaim>,
    pub pod_usage: UsageRead<PodKey, PodSample>,
    /// By node name.
    pub node_usage: UsageRead<String>,
}

impl SideReads {
    pub(super) fn node_usage_of(result: &MetricsResult<NodeMetrics>) -> UsageRead<String> {
        UsageRead::of(result, |node| (node.name.clone(), node.usage))
    }

    fn pod_usage_of(result: &MetricsResult<PodMetrics>) -> UsageRead<PodKey, PodSample> {
        UsageRead::of(result, |pod| {
            ((pod.namespace.clone(), pod.name.clone()), pod.sample())
        })
    }
}

fn trimmed_meta(meta: &mut ObjectMeta) -> ObjectMeta {
    ObjectMeta {
        name: meta.name.take(),
        namespace: meta.namespace.take(),
        uid: meta.uid.take(),
        creation_timestamp: meta.creation_timestamp.take(),
        deletion_timestamp: meta.deletion_timestamp.take(),
        ..ObjectMeta::default()
    }
}

fn trim_event(event: &mut Event) {
    event.metadata = trimmed_meta(&mut event.metadata);
}

fn trim_claim(claim: &mut PersistentVolumeClaim) {
    claim.metadata = trimmed_meta(&mut claim.metadata);
    claim.spec = None;
}

/// What the polls of one feed share.
#[derive(Clone)]
pub(super) struct SideFeed {
    pub(super) client: Client,
    pub(super) limiter: Arc<Semaphore>,
    pub(super) requests: RequestGate,
    pub(super) target: Target,
    pub(super) timing: TelemetryTiming,
    pub(super) reads: watch::Sender<SideReads>,
    /// Who reads what now.
    pub(super) demand: watch::Receiver<SideDemand>,
}

impl SideFeed {
    pub(super) async fn run_warning_events(self) {
        let api = Api::<Event>::all(self.client.clone());
        let params = ListParams::default()
            .fields("type=Warning")
            .limit(PAGE_SIZE);
        self.poll(api, params, trim_event, |reads| &mut reads.warning_events)
            .await;
    }

    pub(super) async fn run_pending_claims(self) {
        let api = Api::<PersistentVolumeClaim>::all(self.client.clone());
        let params = ListParams::default().limit(PAGE_SIZE);
        self.poll(api, params, trim_claim, |reads| &mut reads.pending_claims)
            .await;
    }

    /// Race the whole read (including any queue) against the last reader leaving.
    /// A closed channel keeps its final demand, as in [`wanted`].
    async fn while_wanted<T>(&self, need: SideNeed, read: impl Future<Output = T>) -> Option<T> {
        let mut demand = self.demand.clone();
        let start = *demand.borrow();
        if !start.wants(need) {
            return None;
        }
        let paused = |now: &SideDemand| now.pauses(need) != start.pauses(need) || !now.wants(need);
        tokio::select! {
            biased;
            Ok(_) = demand.wait_for(paused) => None,
            result = read => (!paused(&self.demand.borrow())).then_some(result),
        }
    }

    pub(super) async fn run_pod_usage(mut self) {
        let slot: fn(&mut SideReads) -> &mut UsageRead<PodKey, PodSample> =
            |reads| &mut reads.pod_usage;
        loop {
            wanted(&mut self.demand, SideNeed::PodUsage).await;
            let read = read_pods(&self.client, &self.requests);
            let Some(result) = self.while_wanted(SideNeed::PodUsage, read).await else {
                self.forget_if_unwanted(SideNeed::PodUsage, slot);
                continue;
            };
            let next = match result {
                Bounded::Listed(result) => SideReads::pod_usage_of(&result),
                Bounded::TooLarge => UsageRead::TooLarge,
            };
            publish(&self.reads, slot, next);
            self.rest(SideNeed::PodUsage, self.timing.metrics_every, slot)
                .await;
        }
    }

    /// Sleeps `every`, so reads stay that far apart however often readers come and go. If nobody
    /// wants `need` by then, what `slot` held is forgotten: a reader that only moved from one view
    /// to the next keeps its values.
    async fn rest<T: Default + PartialEq>(
        &mut self,
        need: SideNeed,
        every: std::time::Duration,
        slot: fn(&mut SideReads) -> &mut T,
    ) {
        tokio::time::sleep(every).await;
        self.forget_if_unwanted(need, slot);
    }

    fn forget_if_unwanted<T: Default + PartialEq>(
        &self,
        need: SideNeed,
        slot: fn(&mut SideReads) -> &mut T,
    ) {
        if !self.demand.borrow().wants(need) {
            publish(&self.reads, slot, T::default());
        }
    }

    async fn poll<K>(
        mut self,
        api: Api<K>,
        params: ListParams,
        trim: fn(&mut K),
        slot: fn(&mut SideReads) -> &mut SideRead<K>,
    ) where
        K: Clone + DeserializeOwned + std::fmt::Debug + PartialEq,
    {
        let need = SideNeed::EventsAndClaims;
        loop {
            wanted(&mut self.demand, need).await;
            let read = self.read(&api, params.clone(), trim);
            let Some(next) = self.while_wanted(need, read).await else {
                self.forget_if_unwanted(need, slot);
                continue;
            };
            publish(&self.reads, slot, next);
            self.rest(need, self.timing.lists_every, slot).await;
        }
    }

    /// [`Self::read_pages`] within the poll's budget, which also covers waiting for a slot.
    async fn read<K>(&self, api: &Api<K>, params: ListParams, trim: fn(&mut K)) -> SideRead<K>
    where
        K: Clone + DeserializeOwned + std::fmt::Debug,
    {
        let budget = self.timing.list_timeout.saturating_mul(POLL_BUDGET_PAGES);
        tokio::time::timeout(budget, self.read_pages(api, params, trim))
            .await
            .unwrap_or_else(|_| SideRead::Failed(timed_out()))
    }

    /// Every page of a list, trimmed. All or nothing: a list cut short is no answer.
    async fn read_pages<K>(
        &self,
        api: &Api<K>,
        mut params: ListParams,
        trim: fn(&mut K),
    ) -> SideRead<K>
    where
        K: Clone + DeserializeOwned + std::fmt::Debug,
    {
        let Ok(_slot) = self.limiter.acquire().await else {
            return SideRead::Failed(CheckFailure {
                cause: FailureCause::Failed,
                detail: SafeErrorText::reduced("the feed is stopping"),
            });
        };
        let mut items = Vec::new();
        loop {
            let listing = self.requests.run(api.list(&params));
            let page = match tokio::time::timeout(self.timing.list_timeout, listing).await {
                Ok(Ok(page)) => page,
                Ok(Err(err)) => return SideRead::Failed(failure_of(&err, &self.target)),
                Err(_) => return SideRead::Failed(timed_out()),
            };
            for mut item in page.items {
                trim(&mut item);
                items.push(item);
            }
            if items.len() > MAX_OBJECTS_PER_KIND {
                return SideRead::TooLarge;
            }
            match page.metadata.continue_.filter(|token| !token.is_empty()) {
                Some(token) => params = params.continue_token(&token),
                None => return SideRead::Current(items.into()),
            }
        }
    }
}

/// Sets one read, waking listeners only if it changed.
fn publish<T: PartialEq>(
    reads: &watch::Sender<SideReads>,
    slot: fn(&mut SideReads) -> &mut T,
    next: T,
) {
    reads.send_if_modified(|current| {
        let held = slot(current);
        let changed = *held != next;
        *held = next;
        changed
    });
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::metrics::MetricsList;

    fn failure() -> CheckFailure {
        CheckFailure {
            cause: FailureCause::Forbidden,
            detail: SafeErrorText::reduced("forbidden"),
        }
    }

    /// A feed on a server that answers every list with an empty page and another token.
    #[allow(clippy::disallowed_methods)] // No cluster and no credentials: a stub transport.
    fn feed_on_endless_pages(list_timeout: Duration) -> (SideFeed, watch::Receiver<SideReads>) {
        let service = tower::service_fn(|_: http::Request<kube::client::Body>| async {
            let page = r#"{"apiVersion":"v1","kind":"EventList",
                "metadata":{"continue":"more"},"items":[]}"#;
            Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .header("content-type", "application/json")
                    .body(kube::client::Body::from(page.as_bytes().to_vec()))
                    .unwrap(),
            )
        });
        let (reads, seen) = watch::channel(SideReads::default());
        let feed = SideFeed {
            client: Client::new(service, "default"),
            limiter: Arc::new(Semaphore::new(1)),
            requests: RequestGate::default(),
            target: Target::default(),
            timing: TelemetryTiming {
                list_timeout,
                ..TelemetryTiming::default()
            },
            reads,
            demand: watch::channel(SideDemand::EVERYTHING).1,
        };
        (feed, seen)
    }

    /// A feed on a server that answers every list with one empty page, counting the requests, and
    /// polling every `every` while `demands` wants it.
    #[allow(clippy::disallowed_methods)] // No cluster and no credentials: a stub transport.
    fn counted_feed(
        demands: &super::super::SideDemands,
        every: Duration,
    ) -> (SideFeed, watch::Receiver<SideReads>, Arc<AtomicUsize>) {
        let sent = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&sent);
        let service = tower::service_fn(move |_: http::Request<kube::client::Body>| {
            counter.fetch_add(1, Ordering::SeqCst);
            async {
                let page = r#"{"apiVersion":"v1","kind":"EventList","metadata":{},"items":[]}"#;
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(page.as_bytes().to_vec()))
                        .unwrap(),
                )
            }
        });
        let (reads, seen) = watch::channel(SideReads::default());
        let feed = SideFeed {
            client: Client::new(service, "default"),
            limiter: Arc::new(Semaphore::new(1)),
            requests: RequestGate::default(),
            target: Target::default(),
            timing: TelemetryTiming {
                lists_every: every,
                ..TelemetryTiming::default()
            },
            reads,
            demand: demands.follow("a"),
        };
        (feed, seen, sent)
    }

    #[tokio::test]
    async fn a_pause_between_polls_of_the_future_still_cancels_the_old_read() {
        let demands = super::super::SideDemands::default();
        let (feed, _, _) = counted_feed(&demands, Duration::from_secs(60));
        let reader = demands.want("a", SideNeed::PodUsage);
        let mut read =
            std::pin::pin!(feed.while_wanted(SideNeed::PodUsage, std::future::pending::<()>()));
        assert!(futures::poll!(&mut read).is_pending());
        drop(demands.want("a", SideNeed::EventsAndClaims));
        assert!(futures::poll!(&mut read).is_pending(), "unrelated pause");
        drop(reader);
        let _again = demands.want("a", SideNeed::PodUsage);
        assert_eq!(futures::poll!(&mut read), std::task::Poll::Ready(None));
    }

    #[tokio::test]
    async fn a_queued_read_gives_up_its_turn_when_the_last_reader_leaves() {
        let demands = super::super::SideDemands::default();
        let (feed, mut seen, sent) = counted_feed(&demands, Duration::from_secs(60));
        let reader = demands.want("a", SideNeed::EventsAndClaims);
        let limiter = feed.limiter.clone();
        let held = limiter.acquire().await.unwrap();
        let mut poll = std::pin::pin!(feed.run_warning_events());
        assert!(futures::poll!(&mut poll).is_pending());
        drop(reader);
        drop(held);
        assert!(futures::poll!(&mut poll).is_pending());
        assert_eq!(limiter.available_permits(), 1);
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        assert!(!seen.has_changed().unwrap());

        let _again = demands.want("a", SideNeed::EventsAndClaims);
        tokio::select! {
            _ = &mut poll => panic!("poll stopped"),
            result = tokio::time::timeout(Duration::from_secs(5), seen.changed()) => result.unwrap().unwrap(),
        }
        assert!(seen.borrow().warning_events.current().is_some());
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods)] // A stub transport, as in counted_feed.
    async fn leaving_mid_list_releases_the_slot_and_the_next_reader_starts_at_page_one() {
        let demands = super::super::SideDemands::default();
        let (mut feed, mut seen, _) = counted_feed(&demands, Duration::from_secs(60));
        let (pages, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let mut first = true;
        let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let continuation = request
                .uri()
                .query()
                .unwrap_or_default()
                .contains("continue=more");
            pages.send(continuation).unwrap();
            let more = std::mem::take(&mut first);
            async move {
                if continuation {
                    std::future::pending::<()>().await;
                }
                let page = if more {
                    r#"{"apiVersion":"v1","kind":"EventList","metadata":{"continue":"more"},"items":[]}"#
                } else {
                    r#"{"apiVersion":"v1","kind":"EventList","metadata":{},"items":[]}"#
                };
                Ok::<_, std::convert::Infallible>(http::Response::new(kube::client::Body::from(
                    page.as_bytes().to_vec(),
                )))
            }
        });
        feed.client = Client::new(service, "default");
        let limiter = feed.limiter.clone();
        let reader = demands.want("a", SideNeed::EventsAndClaims);
        let poll = tokio::spawn(feed.run_warning_events());
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(requests.recv().await, Some(false));
            assert_eq!(requests.recv().await, Some(true));
            drop(reader);
            let slot = limiter.acquire().await.unwrap();
            assert!(!seen.has_changed().unwrap(), "no partial result or failure");
            let _again = demands.want("a", SideNeed::EventsAndClaims);
            drop(slot);
            assert_eq!(requests.recv().await, Some(false));
            seen.changed().await.unwrap();
            assert!(seen.borrow().warning_events.current().is_some());
        })
        .await
        .unwrap();
        poll.abort();
    }

    #[allow(clippy::disallowed_methods)] // A stub transport, as in counted_feed.
    async fn check_cancelled_refresh<F>(
        need: SideNeed,
        run: impl FnOnce(SideFeed) -> F,
        page: &'static str,
        is_current: impl Fn(&SideReads) -> bool,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        let demands = super::super::SideDemands::default();
        let every = Duration::from_millis(5);
        let (mut feed, mut seen, _) = counted_feed(&demands, every);
        feed.timing.metrics_every = every;
        let (started, mut refreshing) = tokio::sync::mpsc::unbounded_channel();
        let mut first = Some(page);
        let service = tower::service_fn(move |_: http::Request<kube::client::Body>| {
            let page = first.take();
            let started = started.clone();
            async move {
                let Some(page) = page else {
                    started.send(()).unwrap();
                    return std::future::pending().await;
                };
                Ok::<_, std::convert::Infallible>(http::Response::new(kube::client::Body::from(
                    page.as_bytes().to_vec(),
                )))
            }
        });
        feed.client = Client::new(service, "default");
        let reader = demands.want("a", need);
        let poll = tokio::spawn(run(feed));
        tokio::time::timeout(Duration::from_secs(5), async {
            seen.changed().await.unwrap();
            refreshing.recv().await.unwrap();
            assert!(is_current(&seen.borrow()));
            drop(reader);
            seen.changed().await.unwrap();
            assert_eq!(*seen.borrow(), SideReads::default());
        })
        .await
        .unwrap();
        poll.abort();
    }

    #[tokio::test]
    async fn leaving_during_a_pod_usage_refresh_forgets_the_previous_sample() {
        check_cancelled_refresh(
            SideNeed::PodUsage,
            SideFeed::run_pod_usage,
            r#"{"items":[{"metadata":{"namespace":"n","name":"p"},
                "containers":[{"name":"c","usage":{"cpu":"1m","memory":"1Mi"}}]}]}"#,
            |reads| reads.pod_usage.get(&("n".into(), "p".into())).is_some(),
        )
        .await;
    }

    #[tokio::test]
    async fn leaving_during_an_events_refresh_forgets_the_previous_list() {
        check_cancelled_refresh(
            SideNeed::EventsAndClaims,
            SideFeed::run_warning_events,
            r#"{"apiVersion":"v1","kind":"EventList","metadata":{},"items":[{"metadata":{"name":"e"}}]}"#,
            |reads| reads.warning_events.current().is_some_and(|events| events.len() == 1),
        )
        .await;
    }

    #[tokio::test]
    async fn leaving_during_a_claims_refresh_forgets_the_previous_list() {
        check_cancelled_refresh(
            SideNeed::EventsAndClaims,
            SideFeed::run_pending_claims,
            r#"{"apiVersion":"v1","kind":"PersistentVolumeClaimList","metadata":{},
                "items":[{"metadata":{"name":"data"}}]}"#,
            |reads| {
                reads
                    .pending_claims
                    .current()
                    .is_some_and(|claims| claims.len() == 1)
            },
        )
        .await;
    }

    #[tokio::test]
    async fn events_are_polled_only_while_someone_reads_them() {
        let demands = super::super::SideDemands::default();
        let (feed, mut seen, sent) = counted_feed(&demands, Duration::from_millis(5));
        let poll = tokio::spawn(feed.run_warning_events());
        let _usage_only = demands.want("a", SideNeed::PodUsage);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(sent.load(Ordering::SeqCst), 0, "nobody reads events");
        assert_eq!(seen.borrow().warning_events, SideRead::Waiting);

        let reader = demands.want("a", SideNeed::EventsAndClaims);
        tokio::time::timeout(
            Duration::from_secs(5),
            seen.wait_for(|reads| reads.warning_events.current().is_some()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(sent.load(Ordering::SeqCst) >= 1);

        drop(reader);
        tokio::time::timeout(
            Duration::from_secs(5),
            seen.wait_for(|reads| reads.warning_events == SideRead::Waiting),
        )
        .await
        .expect("the last read is forgotten once nobody reads it")
        .unwrap();
        let stopped_at = sent.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(sent.load(Ordering::SeqCst), stopped_at, "polling stopped");
        poll.abort();
    }

    #[tokio::test]
    async fn a_reader_moving_between_views_keeps_the_values_and_the_pace() {
        let demands = super::super::SideDemands::default();
        let (feed, mut seen, sent) = counted_feed(&demands, Duration::from_secs(60));
        let poll = tokio::spawn(feed.run_warning_events());
        let first = demands.want("a", SideNeed::EventsAndClaims);
        tokio::time::timeout(
            Duration::from_secs(5),
            seen.wait_for(|reads| reads.warning_events.current().is_some()),
        )
        .await
        .unwrap()
        .unwrap();
        drop(first);
        let _next = demands.want("a", SideNeed::EventsAndClaims);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(seen.borrow().warning_events.current().is_some(), "kept");
        assert_eq!(
            sent.load(Ordering::SeqCst),
            1,
            "no read before the interval ends"
        );
        poll.abort();
    }

    #[tokio::test]
    async fn endless_empty_pages_end_in_a_failure_and_free_the_slot() {
        let (feed, _seen) = feed_on_endless_pages(Duration::from_millis(10));
        let api = Api::<Event>::all(feed.client.clone());
        let read = feed.read(&api, ListParams::default(), trim_event).await;
        assert_eq!(read, SideRead::Failed(timed_out()));
        assert_eq!(feed.limiter.available_permits(), 1);
    }

    #[tokio::test]
    async fn waiting_for_a_slot_counts_against_the_budget() {
        let (feed, _seen) = feed_on_endless_pages(Duration::from_millis(5));
        let _held = feed.limiter.clone().acquire_owned().await.unwrap();
        let api = Api::<Event>::all(feed.client.clone());
        let read = feed.read(&api, ListParams::default(), trim_event).await;
        assert_eq!(read, SideRead::Failed(timed_out()));
    }

    #[test]
    fn only_a_successful_read_has_objects() {
        let current: SideRead<u8> = SideRead::Current(Arc::from([1, 2]));
        assert_eq!(current.current(), Some(&[1, 2][..]));
        assert_eq!(SideRead::<u8>::Waiting.current(), None);
        assert_eq!(SideRead::<u8>::TooLarge.current(), None);
        assert_eq!(SideRead::<u8>::Failed(failure()).current(), None);
    }

    #[test]
    fn a_failed_read_replaces_what_was_held() {
        let (reads, seen) = watch::channel(SideReads::default());
        let slot: fn(&mut SideReads) -> &mut SideRead<Event> = |r| &mut r.warning_events;
        publish(
            &reads,
            slot,
            SideRead::Current(Arc::from([Event::default()])),
        );
        assert!(seen.borrow().warning_events.current().is_some());
        publish(&reads, slot, SideRead::Failed(failure()));
        assert_eq!(seen.borrow().warning_events.current(), None);
    }

    #[test]
    fn usage_is_keyed_and_a_failed_poll_has_none() {
        let node = NodeMetrics {
            name: "a".into(),
            timestamp: None,
            window: None,
            usage: Usage::default(),
        };
        let listed = Ok(MetricsList {
            items: vec![node],
            skipped: 0,
        });
        let usage = SideReads::node_usage_of(&listed);
        assert!(usage.get(&"a".to_owned()).is_some());
        assert!(usage.get(&"b".to_owned()).is_none());
        let failed = SideReads::node_usage_of(&Err(MetricsError::NotInstalled));
        assert_eq!(failed, UsageRead::Unavailable(MetricsError::NotInstalled));
        assert!(failed.get(&"a".to_owned()).is_none());
    }

    #[test]
    fn trimming_keeps_what_the_dashboard_reads() {
        let mut claim = PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: Some("data".into()),
                annotations: Some(BTreeMap::from([("a".to_owned(), "b".to_owned())])),
                ..ObjectMeta::default()
            },
            spec: Some(Default::default()),
            status: Some(k8s_openapi::api::core::v1::PersistentVolumeClaimStatus {
                phase: Some("Pending".into()),
                ..Default::default()
            }),
        };
        trim_claim(&mut claim);
        assert_eq!(claim.metadata.name.as_deref(), Some("data"));
        assert!(claim.metadata.annotations.is_none() && claim.spec.is_none());
        assert_eq!(crate::dashboard::count_pending_claims([&claim]), 1);
    }
}
