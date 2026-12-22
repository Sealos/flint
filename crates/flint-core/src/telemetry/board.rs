//! The feeds running now, readable from the front end without going through the manager's loop.

// module-tests: ../manager.rs

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use jiff::Timestamp;
use tokio::sync::watch;

use super::{
    Availability, CheckFailure, FailureCause, KeptCoverage, KeptDiscovery, KindCheck, RequestGate,
    SideDemand, SideDemands, SideInterest, SideNeed, SideReads, Telemetry, TelemetrySnapshot,
};
use crate::cluster::{ClusterId, SafeErrorText};
use crate::metrics_trend::TrendStore;
use crate::recheck::ContextPin;

/// The most actionable cause among every failure of `failed`: a sign-in, then a denied
/// permission, then a generic failure. The aged snapshot drops the per-kind failures, so a later
/// kind's sign-in failure must not be lost behind an earlier kind's timeout.
fn actionable_cause(failed: &TelemetrySnapshot) -> FailureCause {
    let first = match &failed.availability {
        Availability::CannotBeChecked(Some(failure)) => Some(failure.cause),
        _ => None,
    };
    let kinds = failed.kinds.iter().filter_map(|(_, check)| match check {
        KindCheck::Failed(failure) => Some(failure.cause),
        _ => None,
    });
    let causes: Vec<FailureCause> = first.into_iter().chain(kinds).collect();
    [FailureCause::LoginFailed, FailureCause::Forbidden]
        .into_iter()
        .find(|cause| causes.contains(cause))
        .unwrap_or(FailureCause::Failed)
}

/// `good` as last values: readable, its age said in the status, and worth no alert change, since
/// a pass that could not check the cluster clears nothing and raises nothing.
fn aged(
    good: &TelemetrySnapshot,
    reason: &str,
    cause: FailureCause,
    now: Timestamp,
) -> Arc<TelemetrySnapshot> {
    let minutes = now.duration_since(good.at).as_secs().max(0) / 60;
    let age = match minutes {
        0 => "under a minute old".to_owned(),
        1 => "1 minute old".to_owned(),
        minutes => format!("{minutes} minutes old"),
    };
    let mut snapshot = good.clone();
    snapshot.availability = Availability::CannotBeChecked(Some(CheckFailure {
        cause,
        detail: SafeErrorText::reduced(&format!("{reason}; showing last values, {age}")),
    }));
    Arc::new(snapshot)
}

/// What is known about one cluster with a running feed.
#[derive(Clone, Debug)]
pub struct ClusterTelemetry {
    pub snapshot: Arc<TelemetrySnapshot>,
    /// Warning events, claims and usage, each with its own state.
    pub reads: SideReads,
    /// The feed has stopped, so `reads` are its last values and nothing polls any more.
    pub stopped: bool,
    /// These are the last values an earlier feed of the same slot read, shown until the feed
    /// that serves the cluster now reads it: a feed handed from the slot to keep watching, say.
    /// Their age is the snapshot's, and their discovery vouches for no kind.
    pub carried: bool,
    /// Where the catalog that may vouch for this feed's kinds comes from.
    pub discovery: FeedDiscovery,
    /// The slot this feed was started for. A summary of any other slot is not about this feed.
    pub generation: u64,
    trends: Arc<Mutex<TrendStore>>,
}

/// The discovery that belongs with a feed.
#[derive(Clone, Copy, Debug)]
pub enum FeedDiscovery {
    /// The feed runs on the cluster's slot, whose discovery applies.
    Slot,
    /// The feed runs on a kept-watching connection, and only that connection's discovery applies.
    Kept(KeptCoverage),
}

impl ClusterTelemetry {
    /// A feed's state with no feed behind it, for front-end tests.
    #[cfg(feature = "test-support")]
    pub fn for_tests(availability: Availability, reads: SideReads, stopped: bool) -> Self {
        let mut snapshot = TelemetrySnapshot::starting("test".into(), Timestamp::now());
        snapshot.availability = availability;
        Self {
            snapshot: Arc::new(snapshot),
            reads,
            stopped,
            carried: false,
            discovery: FeedDiscovery::Slot,
            generation: 0,
            trends: Arc::default(),
        }
    }

    /// Gives a front-end test samples without a running feed.
    #[cfg(feature = "test-support")]
    pub fn with_trends_for_tests(mut self, trends: TrendStore) -> Self {
        self.trends = Arc::new(Mutex::new(trends));
        self
    }

    /// Runs `read` on this feed's trends, whose series are under the cluster's name. Keep it
    /// short: the feed's metrics poll waits on the same lock.
    pub fn with_trends<R>(&self, read: impl FnOnce(&TrendStore) -> R) -> R {
        read(&self.trends.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Wakes when the telemetry it follows changes, or a feed of it starts or stops: every cluster's,
/// or that of the clusters it was asked for.
#[derive(Clone, Debug)]
pub struct TelemetryUpdates {
    signals: Vec<watch::Receiver<u64>>,
    /// Nobody has waited yet.
    first: bool,
}

impl TelemetryUpdates {
    fn of<'a>(signals: impl IntoIterator<Item = &'a watch::Sender<u64>>) -> Self {
        TelemetryUpdates {
            signals: signals.into_iter().map(watch::Sender::subscribe).collect(),
            first: true,
        }
    }

    /// Waits for the next change. The first call resolves at once, and changes since the last
    /// call count as one. `false` once the core stopped. Cancel-safe. Following no cluster, it
    /// waits for good after the first call.
    pub async fn changed(&mut self) -> bool {
        if !std::mem::take(&mut self.first) {
            if self.signals.is_empty() {
                return std::future::pending().await;
            }
            let next = self.signals.iter_mut().map(|s| Box::pin(s.changed()));
            if futures::future::select_all(next).await.0.is_err() {
                return false;
            }
        }
        // The caller reads all of them next, so what has changed by now wakes it no second time.
        for signal in &mut self.signals {
            signal.borrow_and_update();
        }
        true
    }
}

/// Counts one cluster's changes, for who follows that cluster and for who follows them all.
#[derive(Clone, Debug)]
pub(super) struct ClusterSignal {
    own: watch::Sender<u64>,
    all: watch::Sender<u64>,
}

impl ClusterSignal {
    pub(super) fn bump(&self) {
        for signal in [&self.own, &self.all] {
            signal.send_modify(|count| *count += 1);
        }
    }

    #[cfg(test)]
    pub(super) fn for_tests() -> Self {
        ClusterSignal {
            own: watch::channel(0).0,
            all: watch::channel(0).0,
        }
    }
}

#[derive(Debug)]
struct Entry {
    latest: watch::Receiver<Arc<TelemetrySnapshot>>,
    side: watch::Receiver<SideReads>,
    trends: Arc<Mutex<TrendStore>>,
    /// The newest pass that could read the cluster, for showing it with its age.
    last_good: Arc<Mutex<Option<Arc<TelemetrySnapshot>>>>,
    /// The feed has stopped: its last values stay, in memory only, until the entry is removed.
    held: Option<SideReads>,
    /// The definition the feed's connection was on when it started.
    pin: ContextPin,
    /// A kept feed's own discovery. `None` for a feed on a slot.
    kept: Option<watch::Receiver<KeptCoverage>>,
    /// The slot this feed was started for.
    generation: u64,
}

/// The last values a feed read before it was replaced or stopped, kept for the next feed of the
/// same slot until that one reads.
#[derive(Debug)]
struct Carried {
    generation: u64,
    /// The endpoint the feed that read them was on.
    pin: ContextPin,
    snapshot: Arc<TelemetrySnapshot>,
    reads: SideReads,
    trends: Arc<Mutex<TrendStore>>,
    /// How they are shown now.
    carry: CarryAs,
}

/// How values kept from an earlier feed are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CarryAs {
    /// Until another feed of the same slot reads: shown, as checking nothing now.
    HandingOver,
    /// Nothing reads the cluster, paused with its connection up: shown as a stopped feed's.
    Stopped,
}

impl Carried {
    fn read(&self) -> ClusterTelemetry {
        let stopped = self.carry == CarryAs::Stopped;
        ClusterTelemetry {
            // As read while another feed takes over, so views show them. Stopped, they are aged
            // as a held feed's are: nothing checks the cluster now, which the views say instead
            // of showing them as current. Their discovery vouches for no kind either way, so no
            // reader raises or clears a problem or an alert on them.
            snapshot: if stopped {
                aged(
                    &self.snapshot,
                    "kubeconfig paused",
                    FailureCause::Failed,
                    Timestamp::now(),
                )
            } else {
                Arc::clone(&self.snapshot)
            },
            reads: self.reads.clone(),
            stopped,
            carried: !stopped,
            // An ended connection vouches for no kind.
            discovery: FeedDiscovery::Kept(KeptCoverage::NONE),
            generation: self.generation,
            trends: Arc::clone(&self.trends),
        }
    }
}

impl Entry {
    /// What it read last, to carry over to the next feed, if it read anything.
    fn carried(&self) -> Option<Carried> {
        let good = self
            .last_good
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        Some(Carried {
            generation: self.generation,
            pin: self.pin.clone(),
            snapshot: good,
            reads: self
                .held
                .clone()
                .unwrap_or_else(|| self.side.borrow().clone()),
            trends: Arc::clone(&self.trends),
            carry: CarryAs::HandingOver,
        })
    }

    /// Whether a pass of its own has ended, read or not: its own result then speaks for the
    /// cluster, failure included, not values carried from an earlier feed.
    fn has_tried(&self) -> bool {
        self.has_read() || !matches!(self.latest.borrow().availability, Availability::Starting)
    }

    /// Whether a pass of its feed read the cluster.
    fn has_read(&self) -> bool {
        self.last_good
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// What may vouch for this feed's kinds. A stopped feed's connection vouches for nothing.
    fn discovery(&self) -> FeedDiscovery {
        match &self.kept {
            None => FeedDiscovery::Slot,
            Some(_) if self.held.is_some() => FeedDiscovery::Kept(KeptCoverage::NONE),
            Some(found) => FeedDiscovery::Kept(*found.borrow()),
        }
    }

    /// `None` once the feed's tasks have ended, so a stopped feed is never read as live. A feed
    /// that can no longer read its cluster shows what it last read, with its age.
    fn read(&self) -> Option<ClusterTelemetry> {
        let last_good = || {
            self.last_good
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        };
        let telemetry = |snapshot, reads| ClusterTelemetry {
            snapshot,
            reads,
            stopped: self.held.is_some(),
            carried: false,
            discovery: self.discovery(),
            generation: self.generation,
            trends: Arc::clone(&self.trends),
        };
        if let Some(reads) = &self.held {
            let good = last_good()?;
            let snapshot = aged(
                &good,
                "sign-in needed",
                FailureCause::Failed,
                Timestamp::now(),
            );
            return Some(telemetry(snapshot, reads.clone()));
        }
        self.latest.has_changed().ok()?;
        let latest = self.latest.borrow().clone();
        let snapshot = match (&latest.availability, last_good()) {
            (Availability::CannotBeChecked(_), Some(good)) => aged(
                &good,
                "cluster unreachable",
                actionable_cause(&latest),
                Timestamp::now(),
            ),
            _ => latest,
        };
        Some(telemetry(snapshot, self.side.borrow().clone()))
    }
}

/// The running feeds by cluster. The manager writes it; clones read it.
#[derive(Clone, Debug)]
pub(crate) struct TelemetryBoard {
    pub(crate) suppressions: crate::suppressions::Store,
    feeds: Arc<Mutex<BTreeMap<ClusterId, Entry>>>,
    /// Each cluster's last values from a feed that was replaced or stopped (#1261).
    carried: Arc<Mutex<BTreeMap<ClusterId, Carried>>>,
    /// Counts the changes of every cluster.
    version: watch::Sender<u64>,
    /// Counts each cluster's own, from when someone first followed it or its first feed.
    signals: Arc<Mutex<BTreeMap<ClusterId, watch::Sender<u64>>>>,
    /// Shared by every feed of this core whose credential is a token file.
    token_file_requests: RequestGate,
    /// Who reads each cluster's side reads, whether or not its feed runs.
    demands: SideDemands,
}

impl Default for TelemetryBoard {
    fn default() -> Self {
        Self {
            suppressions: Default::default(),
            feeds: Arc::default(),
            carried: Arc::default(),
            version: watch::channel(0).0,
            signals: Arc::default(),
            token_file_requests: RequestGate::token_file_limit(),
            demands: SideDemands::default(),
        }
    }
}

impl TelemetryBoard {
    /// What a feed of `cluster` starts its side polls by.
    pub(crate) fn side_demand(&self, cluster: &str) -> watch::Receiver<SideDemand> {
        self.demands.follow(cluster)
    }

    /// Has `cluster`'s feed, now and later ones, poll `need` until the interest is dropped.
    pub(crate) fn want_side_reads(&self, cluster: &str, need: SideNeed) -> SideInterest {
        self.demands.want(cluster, need)
    }

    /// The gate for a feed, by whether its client rereads a token file.
    pub(crate) fn request_gate(&self, reads_token_file: bool) -> RequestGate {
        if reads_token_file {
            self.token_file_requests.clone()
        } else {
            RequestGate::default()
        }
    }

    fn feeds(&self) -> MutexGuard<'_, BTreeMap<ClusterId, Entry>> {
        self.feeds.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lists `feed` as `cluster`'s, in place of any before it.
    pub(crate) fn publish(
        &self,
        cluster: &str,
        generation: u64,
        pin: ContextPin,
        feed: &mut Telemetry,
        trends: Arc<Mutex<TrendStore>>,
    ) {
        self.list(cluster, generation, pin, feed, trends, None);
    }

    /// Lists a kept connection's `feed`, which runs `discovery` for as long as it runs.
    pub(crate) fn publish_kept(
        &self,
        cluster: &str,
        generation: u64,
        pin: ContextPin,
        feed: &mut Telemetry,
        trends: Arc<Mutex<TrendStore>>,
        discovery: KeptDiscovery,
    ) {
        // A channel per feed: a result of an earlier connection has nowhere to land.
        let (found, kept) = watch::channel(KeptCoverage::NONE);
        feed.follow_discovery(discovery, found, self.signal(cluster));
        self.list(cluster, generation, pin, feed, trends, Some(kept));
    }

    fn list(
        &self,
        cluster: &str,
        generation: u64,
        pin: ContextPin,
        feed: &mut Telemetry,
        trends: Arc<Mutex<TrendStore>>,
        kept: Option<watch::Receiver<KeptCoverage>>,
    ) {
        let last_good = Arc::default();
        feed.notify_changes(self.signal(cluster), Arc::clone(&last_good));
        let entry = Entry {
            latest: feed.latest.clone(),
            side: feed.side.clone(),
            trends,
            last_good,
            held: None,
            pin,
            kept,
            generation,
        };
        if let Some(before) = self.feeds().insert(cluster.to_owned(), entry) {
            self.carry(cluster, &before);
        }
        self.signal(cluster).bump();
    }

    /// Keeps `cluster`'s last values after its feed stops, or removes it if it read nothing yet.
    pub(crate) fn hold(&self, cluster: &str) {
        {
            let mut feeds = self.feeds();
            if let Some(entry) = feeds.get_mut(cluster) {
                entry.held = Some(entry.side.borrow().clone());
                let empty = entry
                    .last_good
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_none();
                if empty {
                    feeds.remove(cluster);
                }
            }
        }
        self.signal(cluster).bump();
    }

    /// Keeps only the clusters `keep` accepts.
    pub(crate) fn retain(&self, keep: impl Fn(&str) -> bool) {
        let mut removed = Vec::new();
        self.feeds().retain(|cluster, entry| {
            let kept = keep(cluster);
            if !kept {
                self.carry(cluster, entry);
                removed.push(cluster.clone());
            }
            kept
        });
        self.bump_each(&removed);
    }

    /// Records `cluster`'s latest values as read, as a feed's pass that reached it would.
    #[cfg(test)]
    pub(crate) fn mark_read_for_tests(&self, cluster: &str) {
        if let Some(entry) = self.feeds().get(cluster) {
            let latest = entry.latest.borrow().clone();
            *entry
                .last_good
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(latest);
        }
    }

    /// What counts `cluster`'s changes.
    fn signal(&self, cluster: &str) -> ClusterSignal {
        let mut signals = self.signals.lock().unwrap_or_else(PoisonError::into_inner);
        let own = signals
            .entry(cluster.to_owned())
            .or_insert_with(|| watch::channel(0).0)
            .clone();
        ClusterSignal {
            own,
            all: self.version.clone(),
        }
    }

    fn bump_each(&self, clusters: &[ClusterId]) {
        for cluster in clusters {
            self.signal(cluster).bump();
        }
    }

    /// Keeps what `entry` last read for the cluster's next feed.
    fn carry(&self, cluster: &str, entry: &Entry) {
        if let Some(carried) = entry.carried() {
            self.carried_values().insert(cluster.to_owned(), carried);
        }
    }

    fn carried_values(&self) -> MutexGuard<'_, BTreeMap<ClusterId, Carried>> {
        self.carried.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets the carried values of every cluster and slot generation `keep` does not accept,
    /// and shows the others as it says. Also forgets those a feed of the same slot has replaced
    /// by a pass of its own.
    pub(crate) fn retain_carried(&self, keep: impl Fn(&str, u64) -> Option<CarryAs>) {
        let mut changed = Vec::new();
        {
            let feeds = self.feeds();
            self.carried_values().retain(|cluster, carried| {
                let replaced = feeds.get(cluster).is_some_and(|entry| {
                    entry.generation == carried.generation && entry.has_tried()
                });
                match keep(cluster, carried.generation) {
                    Some(carry) if !replaced => {
                        if carried.carry != carry {
                            changed.push(cluster.clone());
                        }
                        carried.carry = carry;
                        true
                    }
                    _ => {
                        changed.push(cluster.clone());
                        false
                    }
                }
            });
        }
        self.bump_each(&changed);
    }

    /// `cluster`'s values: its feed's once a pass of its own ended, else the last values an
    /// earlier feed of the same slot read ([`ClusterTelemetry::carried`]), else the feed's own.
    pub(crate) fn get(&self, cluster: &str) -> Option<ClusterTelemetry> {
        let feeds = self.feeds();
        let entry = feeds.get(cluster);
        if let Some(entry) = entry.filter(|entry| entry.has_tried()) {
            return entry.read();
        }
        let live = entry.and_then(Entry::read);
        let carried = self
            .carried_values()
            .get(cluster)
            .filter(|carried| {
                live.as_ref()
                    .is_none_or(|t| t.generation == carried.generation)
            })
            .map(Carried::read);
        carried.or(live)
    }

    /// [`Self::get`], only if the feed started on the endpoint of `pin`.
    /// Carried values count only if the feed that read them was on that endpoint too.
    pub(crate) fn get_on(&self, cluster: &str, pin: &ContextPin) -> Option<ClusterTelemetry> {
        let feeds = self.feeds();
        let entry = feeds
            .get(cluster)
            .filter(|entry| entry.pin.same_endpoint_as(pin));
        if let Some(entry) = entry.filter(|entry| entry.has_tried()) {
            return entry.read();
        }
        let live = entry.and_then(Entry::read);
        let carried = self
            .carried_values()
            .get(cluster)
            .filter(|carried| carried.pin.same_endpoint_as(pin))
            .filter(|carried| {
                live.as_ref()
                    .is_none_or(|t| t.generation == carried.generation)
            })
            .map(Carried::read);
        carried.or(live)
    }

    pub(crate) fn all(&self) -> Vec<ClusterTelemetry> {
        let mut clusters: Vec<ClusterId> = self.feeds().keys().cloned().collect();
        clusters.extend(self.carried_values().keys().cloned());
        clusters.sort();
        clusters.dedup();
        clusters
            .iter()
            .filter_map(|cluster| self.get(cluster))
            .collect()
    }

    /// How many follow `cluster` alone, and how many follow every cluster.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn followers(&self, cluster: &str) -> (usize, usize) {
        let signal = self.signal(cluster);
        (signal.own.receiver_count(), signal.all.receiver_count())
    }

    /// Follows every cluster.
    pub(crate) fn updates(&self) -> TelemetryUpdates {
        TelemetryUpdates::of([&self.version])
    }

    /// Follows `clusters` alone, whether or not they have a feed yet.
    pub(crate) fn updates_of<'a>(
        &self,
        clusters: impl IntoIterator<Item = &'a str>,
    ) -> TelemetryUpdates {
        let signals: Vec<_> = clusters
            .into_iter()
            .map(|cluster| self.signal(cluster).own)
            .collect();
        TelemetryUpdates::of(&signals)
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;

    use super::*;
    use crate::telemetry::WatchedKind;

    /// Whether `updates` wakes now.
    fn woken(updates: &mut TelemetryUpdates) -> bool {
        updates.changed().now_or_never().is_some()
    }

    /// Lists a feed of `cluster` that read it, as a running one is listed.
    fn list_read(board: &TelemetryBoard, cluster: &str) {
        let mut good = TelemetrySnapshot::starting(cluster.into(), Timestamp::now());
        good.availability = Availability::Checked;
        let good = Arc::new(good);
        // The sender may go: what the feed last read is kept apart.
        let latest = watch::channel(Arc::clone(&good)).1;
        board.feeds().insert(
            cluster.into(),
            Entry {
                latest,
                side: watch::channel(SideReads::default()).1,
                trends: Arc::default(),
                last_good: Arc::new(Mutex::new(Some(good))),
                held: None,
                pin: ContextPin::stale(),
                kept: None,
                generation: 1,
            },
        );
    }

    // #1166: a view of one cluster sleeps through the others' changes, whatever they are.
    #[test]
    fn a_change_wakes_only_who_follows_its_cluster() {
        let board = TelemetryBoard::default();
        let mut one = board.updates_of(["a"]);
        let mut two = board.updates_of(["a", "b"]);
        let mut all = board.updates();
        let mut none = board.updates_of([]);
        let mut wakes = || [&mut one, &mut two, &mut all, &mut none].map(woken);
        assert_eq!(wakes(), [true; 4], "the first read comes at once");
        assert_eq!(wakes(), [false; 4]);

        // What a feed of the cluster reads.
        board.signal("a").bump();
        assert_eq!(wakes(), [true, true, true, false]);
        board.signal("b").bump();
        assert_eq!(wakes(), [false, true, true, false]);
        board.signal("c").bump();
        assert_eq!(wakes(), [false, false, true, false]);

        // A feed that stops, goes, or leaves values that are dropped or shown another way.
        list_read(&board, "a");
        list_read(&board, "b");
        board.hold("b");
        assert_eq!(wakes(), [false, true, true, false]);
        board.retain(|cluster| cluster != "b");
        assert_eq!(wakes(), [false, true, true, false]);
        board.retain_carried(|_, _| Some(CarryAs::Stopped));
        assert_eq!(wakes(), [false, true, true, false]);
        board.retain_carried(|_, _| Some(CarryAs::Stopped));
        assert_eq!(wakes(), [false; 4], "nothing changed");
        board.retain_carried(|_, _| None);
        assert_eq!(wakes(), [false, true, true, false]);
        board.retain(|_| false);
        assert_eq!(wakes(), [true, true, true, false]);
    }

    #[test]
    fn changes_of_several_clusters_wake_a_set_once() {
        let board = TelemetryBoard::default();
        let mut set = board.updates_of(["a", "b"]);
        assert!(woken(&mut set));
        for cluster in ["a", "b", "a"] {
            board.signal(cluster).bump();
        }
        assert!(woken(&mut set));
        assert!(!woken(&mut set));
    }

    #[test]
    fn following_ends_with_the_core() {
        let board = TelemetryBoard::default();
        let (mut one, mut all) = (board.updates_of(["a"]), board.updates());
        assert!(woken(&mut one) && woken(&mut all));
        drop(board);
        assert_eq!(one.changed().now_or_never(), Some(false));
        assert_eq!(all.changed().now_or_never(), Some(false));
    }

    #[test]
    fn last_values_keep_the_cause_of_the_failed_pass() {
        let board = TelemetryBoard::default();
        let mut good = TelemetrySnapshot::starting("prod".into(), Timestamp::UNIX_EPOCH);
        good.availability = Availability::Checked;
        good.kinds = WatchedKind::ALL.map(|kind| (kind, KindCheck::Current));
        let good = Arc::new(good);
        let (send, latest) = watch::channel(Arc::clone(&good));
        board.feeds().insert(
            "prod".into(),
            Entry {
                latest,
                side: watch::channel(SideReads::default()).1,
                trends: Arc::default(),
                last_good: Arc::new(Mutex::new(Some(Arc::clone(&good)))),
                held: None,
                pin: ContextPin::stale(),
                kept: Some(watch::channel(KeptCoverage::NONE).1),
                generation: 1,
            },
        );
        for cause in [FailureCause::LoginFailed, FailureCause::Forbidden] {
            let failure = CheckFailure {
                cause,
                detail: SafeErrorText::reduced("denied"),
            };
            let mut failed = TelemetrySnapshot::starting("prod".into(), Timestamp::now());
            failed.kinds = WatchedKind::ALL.map(|kind| (kind, KindCheck::Failed(failure.clone())));
            failed.availability = Availability::CannotBeChecked(Some(failure));
            send.send(Arc::new(failed)).unwrap();

            let snapshot = board.get("prod").unwrap().snapshot;
            let Availability::CannotBeChecked(Some(reason)) = &snapshot.availability else {
                panic!("{:?}", snapshot.availability);
            };
            assert_eq!(reason.cause, cause);
            assert_eq!(snapshot.at, good.at);
            assert_eq!(snapshot.kinds, good.kinds);
        }
    }

    #[test]
    fn last_values_take_the_most_actionable_cause_across_kinds() {
        let failure = |cause| CheckFailure {
            cause,
            detail: SafeErrorText::reduced("failed"),
        };
        let mixed = |causes: &[FailureCause]| {
            let mut snapshot = TelemetrySnapshot::starting("prod".into(), Timestamp::now());
            for (slot, cause) in snapshot.kinds.iter_mut().zip(causes) {
                slot.1 = KindCheck::Failed(failure(*cause));
            }
            snapshot.availability = Availability::CannotBeChecked(Some(failure(causes[0])));
            snapshot
        };
        use FailureCause::{Failed, Forbidden, LoginFailed, NotServed};
        assert_eq!(actionable_cause(&mixed(&[Failed, Forbidden])), Forbidden);
        assert_eq!(
            actionable_cause(&mixed(&[Failed, LoginFailed])),
            LoginFailed
        );
        assert_eq!(
            actionable_cause(&mixed(&[Forbidden, Failed, LoginFailed])),
            LoginFailed
        );
        assert_eq!(actionable_cause(&mixed(&[Failed, NotServed])), Failed);
    }
}
