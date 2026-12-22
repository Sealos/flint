//! A cluster's problems and node metrics, kept current with no view open (#448, #20), in either
//! watch mode (#715). It follows only a connection the cluster already has.
//!
//! [`Telemetry`] runs typed watches of the kinds in [`WatchedKind`], classifies them with
//! [`Classifier`](crate::problems::Classifier), counts them with
//! [`ProblemSummariser`], and polls node metrics into a [`TrendStore`]. Each change is published
//! as a [`TelemetrySnapshot`].
//!
//! # Read-only, through the connection path
//!
//! A feed starts only from a gated connection and uses only its read client, so it cannot write,
//! and it can only follow a connection the manager was allowed to make: a paused context has
//! none to give. It lists and watches these kinds, reads node metrics, asks once for the
//! server version and asks discovery about add-on kinds, nothing else. ScaledObjects come from
//! KEDA and NodePools and NodeClaims from Karpenter, add-ons: before listing one of them it asks
//! discovery whether the cluster serves it, and where it does not it is known to have none,
//! never listed, and asked about again only every ten minutes. Helm's release Secrets and
//! ConfigMaps are listed and watched as metadata only, by Helm's own label, so the feed never
//! receives a release's contents or another Secret. Argo CD Applications and Flux
//! Kustomizations and HelmReleases require positive discovery before a list or watch.
//! The owner of a connection stops the feed when it pauses or drops that connection.
//!
//! # Missing data is never zero
//!
//! A kind is usable only once its list has loaded and its watch has opened. Until then, and
//! after a failure, its categories are unknown in [`TelemetrySnapshot::counts`] and its problem
//! kinds are in [`TelemetrySnapshot::unchecked`]. Warning events and pending claims are not
//! watched: they are polled into [`SideReads`], each with its own state, and those two categories
//! of the snapshot stay unknown. Those polls, and the one of pod usage, run only while a reader
//! holds a [`SideInterest`] in them: alerting reads none of them.
//!
//! # Locking
//!
//! Watches change the stores under one lock, held only for the change. A pass takes a snapshot of
//! every kind under that lock, so it sees one moment of the cluster, and judges it after letting
//! go: a watch update never waits for a pass. The snapshot shares the objects, so it costs a
//! reference for every 128 objects and one sum per node. A change during a pass leaves the feed
//! marked as changed, so another pass follows. Passes of a feed run one after another.
//!
//! # Bounds
//!
//! Objects are cut down to what classification reads, and pods' requests and limits to per-node
//! totals and one [`PodRecord`] per pod, at most [`MAX_OBJECTS_PER_KIND`] per kind.
//! A kind over that limit is reported as [`KindCheck::TooLarge`] rather than counted in part.
//! Retries back off up to [`TelemetryTiming::backoff_max`], and lists run a few at a time.

mod board;
mod capacity;
mod checked;
mod chunks;
mod demand;
mod external_secrets;
mod feed;
mod kept_discovery;
mod metrics;
mod objects;
mod pods;
mod problems;
mod served;
mod side;
mod usage;

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{Node, Pod};
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::JoinSet;

pub use self::checked::CheckedObjects;
use crate::alerts::{AlertKey, ClusterSnapshot};
use crate::cluster::{SafeErrorText, Target};
use crate::dashboard::{ProblemCategory, ProblemCounts, ProblemSnapshot, ProblemSummariser};
use crate::held::HeldObjects;
use crate::metrics::MetricsError;
use crate::metrics_trend::TrendStore;
use crate::problem_objects::{KindTally, ObjectKind, ProblemObjects, SeverityCounts};
use crate::problems::{Problem, ProblemId, ProblemKind, ProblemWaits};
use crate::rollout::Rollout;

pub(crate) use board::CarryAs;
pub(crate) use board::TelemetryBoard;
pub use board::{ClusterTelemetry, FeedDiscovery, TelemetryUpdates};
pub use capacity::{Allocatable, ClusterCapacity, Inventory, NodeCapacity, Reserved, UnreadyNode};
pub(crate) use demand::{SideDemand, SideDemands};
pub use demand::{SideInterest, SideInterests, SideNeed};
use feed::KindFeed;
pub(crate) use feed::NamespaceProblemLane;
pub use kept_discovery::KeptCoverage;
pub(crate) use kept_discovery::{DiscoveryPace, KeptDiscovery};
pub use objects::MAX_OBJECTS_PER_KIND;
use objects::{Stores, StoresSnapshot};
pub use pods::{Controllers, PodIndex, PodOwner, PodRecord};
use side::SideFeed;
pub use side::{PodKey, SideRead, SideReads, UsageRead};

/// Lists running at once per cluster, so that starting stays polite to the API server.
const CONCURRENT_LISTS: usize = 3;

/// Telemetry requests running at once across clusters whose credential is a token file. The
/// client rereads that file synchronously, so a stalled mount blocks the worker running the
/// request, and this leaves the core's other workers free.
const CONCURRENT_TOKEN_FILE_REQUESTS: usize = 2;

/// Limits the requests of feeds whose client can block a worker. Open for any other feed, so that
/// a slow cluster does not hold up the rest.
#[derive(Clone, Debug, Default)]
pub(crate) struct RequestGate(Option<Arc<Semaphore>>);

impl RequestGate {
    /// The limit that the token-file feeds of one runtime share.
    pub(crate) fn token_file_limit() -> Self {
        Self(Some(Arc::new(Semaphore::new(
            CONCURRENT_TOKEN_FILE_REQUESTS,
        ))))
    }

    /// Runs `request` once there is room. Time spent waiting counts against a caller's timeout.
    pub(crate) async fn run<F: Future>(&self, request: F) -> F::Output {
        let _permit = match &self.0 {
            Some(limit) => limit.acquire().await.ok(),
            None => None,
        };
        request.await
    }
}

/// A kind of object the feed watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WatchedKind {
    Pods,
    Nodes,
    Jobs,
    Deployments,
    StatefulSets,
    DaemonSets,
    ReplicaSets,
    HorizontalPodAutoscalers,
    /// KEDA's, on a cluster that serves them.
    ScaledObjects,
    /// Karpenter's, on a cluster that serves them.
    NodePools,
    /// Karpenter's, on a cluster that serves them.
    NodeClaims,
    ExternalSecrets,
    ClusterExternalSecrets,
    SecretStores,
    ClusterSecretStores,
    /// Helm's release Secrets, as metadata only.
    HelmSecrets,
    /// The release ConfigMaps of Helm's ConfigMap driver, as metadata only.
    HelmConfigMaps,
    ArgoApplications,
    FluxKustomizations,
    FluxHelmReleases,
}

impl WatchedKind {
    /// Every watched kind.
    pub const ALL: [Self; 20] = [
        Self::Pods,
        Self::Nodes,
        Self::Jobs,
        Self::Deployments,
        Self::StatefulSets,
        Self::DaemonSets,
        Self::ReplicaSets,
        Self::HorizontalPodAutoscalers,
        Self::ScaledObjects,
        Self::NodePools,
        Self::NodeClaims,
        Self::ExternalSecrets,
        Self::ClusterExternalSecrets,
        Self::SecretStores,
        Self::ClusterSecretStores,
        Self::HelmSecrets,
        Self::HelmConfigMaps,
        Self::ArgoApplications,
        Self::FluxKustomizations,
        Self::FluxHelmReleases,
    ];

    pub const fn of_external_secrets(kind: crate::external_secrets::EsKind) -> Self {
        use crate::external_secrets::EsKind;
        match kind {
            EsKind::ExternalSecret => Self::ExternalSecrets,
            EsKind::ClusterExternalSecret => Self::ClusterExternalSecrets,
            EsKind::SecretStore => Self::SecretStores,
            EsKind::ClusterSecretStore => Self::ClusterSecretStores,
        }
    }

    /// Whether a cluster may lack it: it comes from an add-on whose CRD is not installed
    /// everywhere. Not served, it holds no objects, so nothing is unchecked for want of it.
    pub const fn optional(self) -> bool {
        matches!(
            self,
            Self::ScaledObjects
                | Self::NodePools
                | Self::NodeClaims
                | Self::ExternalSecrets
                | Self::ClusterExternalSecrets
                | Self::SecretStores
                | Self::ClusterSecretStores
                | Self::ArgoApplications
                | Self::FluxKustomizations
                | Self::FluxHelmReleases
        )
    }
}

impl KindCheck {
    /// Whether the objects of `kind` are known: current, or an optional kind not served.
    pub fn known(&self, kind: WatchedKind) -> bool {
        match self {
            Self::Current => true,
            Self::Failed(failure) => kind.optional() && failure.cause == FailureCause::NotServed,
            Self::Starting | Self::TooLarge => false,
        }
    }
}

/// Why a kind could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureCause {
    /// The server no longer accepts the credential, or it could not be obtained.
    LoginFailed,
    /// This identity may not list or watch the kind.
    Forbidden,
    /// The cluster does not serve the kind.
    NotServed,
    /// Anything else: a server error, a timeout, a dropped connection.
    Failed,
}

/// A real failure to read a kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckFailure {
    pub cause: FailureCause,
    pub detail: SafeErrorText,
}

/// Whether a kind's objects can be relied on right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum KindCheck {
    /// Its first list and watch have not finished.
    #[default]
    Starting,
    /// Loaded and being watched.
    Current,
    /// It could not be read. The feed keeps retrying.
    Failed(CheckFailure),
    /// It holds more than [`MAX_OBJECTS_PER_KIND`] objects.
    TooLarge,
}

/// Whether the cluster as a whole could be checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Availability {
    /// Nothing has been read yet.
    Starting,
    /// Every watched kind is current.
    Checked,
    /// Some kinds are current, and the rest are in [`TelemetrySnapshot::kinds`].
    Partial,
    /// No kind could be read. Holds the first failure.
    CannotBeChecked(Option<CheckFailure>),
}

/// The state of the node metrics poll.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MetricsCheck {
    /// No poll has finished.
    #[default]
    Waiting,
    /// The last poll returned this many nodes.
    Current { nodes: usize },
    /// The last poll failed. [`MetricsError::NotInstalled`] is the case for an install hint.
    Unavailable(MetricsError),
}

/// The cluster's Kubernetes version, read once per feed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum VersionCheck {
    /// The request has not finished.
    #[default]
    Waiting,
    /// As the server reports it.
    Known(String),
    /// The request failed.
    Unknown,
}

/// What is known about one cluster at one moment.
#[derive(Clone, Debug)]
pub struct TelemetrySnapshot {
    pub cluster: Arc<str>,
    /// When this pass ran.
    pub at: Timestamp,
    pub availability: Availability,
    /// Each watched kind's state, in the order of [`WatchedKind::ALL`].
    pub kinds: [(WatchedKind, KindCheck); WatchedKind::ALL.len()],
    /// Problems of the kinds that could be read.
    pub problems: Arc<[Problem]>,
    /// Fully suppressed groups to retire silently from alert tracking.
    pub suppressed: Vec<AlertKey>,
    /// Every current problem a suppression hides: in none of [`Self::problems`], the counts and
    /// the alerts. A view that shows few or no problems says how many of these there are.
    pub hidden: Arc<[Problem]>,
    /// How many of [`Self::hidden`] would be counted if nothing hid them: one still in its
    /// hold-down would not be.
    pub suppressed_count: usize,
    /// Problem kinds this pass could not fully determine.
    pub unchecked: Vec<ProblemKind>,
    /// Of [`Self::unchecked`], the kinds whose problems found are certain though others may be
    /// missing: a ScaledObject's own failure while HPAs cannot be read.
    pub partial: Vec<ProblemKind>,
    /// Alerts this pass could not judge although their kind was checked: an ExternalSecret whose
    /// target Secret could not be verified. The kind's other objects are judged as usual.
    pub unverified: Vec<AlertKey>,
    /// Problems in [`Self::problems`] not counted yet, because their hold-down has not passed.
    pub settling: Vec<ProblemId>,
    /// The objects with a counted problem, which [`Self::counts`] adds up. Every view's problem
    /// counts and problem lists come from these.
    pub objects: Arc<ProblemObjects>,
    /// The objects this pass judged, so a list can tell a healthy row from one not seen yet.
    pub checked: Arc<CheckedObjects>,
    /// Failing ExternalSecrets grouped under another problem, for the individual list rows.
    pub grouped_external_secrets: Arc<[crate::external_secrets::Subject]>,
    pub counts: ProblemCounts,
    pub metrics: MetricsCheck,
    /// What is paused, held or protected. No problem: nothing here counts, ranks or alerts.
    pub held: Arc<HeldObjects>,
    /// `None` while nodes cannot be relied on.
    pub capacity: Option<ClusterCapacity>,
    /// Of the nodes in [`Self::capacity`], those no new pod can use, sorted by name.
    pub unready_nodes: Arc<[UnreadyNode]>,
    /// Each pod's requests, limits, node and owner. `None` while pods cannot be relied on.
    pub pods: Option<PodIndex>,
    pub inventory: Inventory,
    /// The Deployments mid-rollout, stalled or just finished, one per Deployment. Empty while
    /// Deployments cannot be read.
    pub rollouts: Arc<[Rollout]>,
    pub version: VersionCheck,
}

/// The watched kind an object kind's list comes from. Helm releases have their own check.
const fn watched_of(kind: ObjectKind) -> WatchedKind {
    match kind {
        ObjectKind::Pods => WatchedKind::Pods,
        ObjectKind::Nodes => WatchedKind::Nodes,
        ObjectKind::Jobs => WatchedKind::Jobs,
        ObjectKind::Deployments => WatchedKind::Deployments,
        ObjectKind::StatefulSets => WatchedKind::StatefulSets,
        ObjectKind::DaemonSets => WatchedKind::DaemonSets,
        ObjectKind::Hpas => WatchedKind::HorizontalPodAutoscalers,
        ObjectKind::ScaledObjects => WatchedKind::ScaledObjects,
        ObjectKind::NodePools => WatchedKind::NodePools,
        ObjectKind::NodeClaims => WatchedKind::NodeClaims,
        ObjectKind::ExternalSecrets => WatchedKind::ExternalSecrets,
        ObjectKind::ClusterExternalSecrets => WatchedKind::ClusterExternalSecrets,
        ObjectKind::SecretStores => WatchedKind::SecretStores,
        ObjectKind::ClusterSecretStores => WatchedKind::ClusterSecretStores,
        ObjectKind::HelmReleases => WatchedKind::HelmSecrets,
        ObjectKind::ArgoApplications => WatchedKind::ArgoApplications,
        ObjectKind::FluxKustomizations => WatchedKind::FluxKustomizations,
        ObjectKind::FluxHelmReleases => WatchedKind::FluxHelmReleases,
    }
}

impl TelemetrySnapshot {
    fn starting(cluster: Arc<str>, at: Timestamp) -> Self {
        let mut summariser = ProblemSummariser::default();
        Self {
            cluster,
            at,
            availability: Availability::Starting,
            kinds: WatchedKind::ALL.map(|kind| (kind, KindCheck::Starting)),
            problems: Arc::from([]),
            suppressed: Vec::new(),
            hidden: Arc::default(),
            suppressed_count: 0,
            unchecked: problems::ALL_PROBLEM_KINDS.to_vec(),
            unverified: Vec::new(),
            partial: Vec::new(),
            settling: Vec::new(),
            objects: Arc::new(ProblemObjects::unavailable()),
            checked: Arc::default(),
            grouped_external_secrets: Arc::default(),
            counts: summariser.summarise(&ProblemSnapshot::unavailable(), at),
            metrics: MetricsCheck::Waiting,
            held: Arc::default(),
            capacity: None,
            unready_nodes: Arc::default(),
            pods: None,
            inventory: Inventory::default(),
            rollouts: Arc::from([]),
            version: VersionCheck::Waiting,
        }
    }

    /// The state of `kind`.
    pub fn kind(&self, kind: WatchedKind) -> &KindCheck {
        &self.kinds[kind as usize].1
    }

    /// Its problem objects past their hold-down, by worst severity: the one count a cluster's
    /// badge shows and its card is ordered by (#1263), incomplete when a category could not be
    /// read. `None` while this pass read no kind that can hold a problem, so that nothing reads
    /// as none.
    pub fn problem_badge(&self) -> Option<SeverityCounts> {
        let read = matches!(
            self.availability,
            Availability::Checked | Availability::Partial
        ) && self
            .kinds
            .iter()
            .any(|(kind, check)| *kind != WatchedKind::ReplicaSets && *check == KindCheck::Current);
        read.then(|| self.objects.badge())
    }

    /// Counts `problems` into `objects` again, holding the `settling` ones back and reading every
    /// category, with the grouped ExternalSecrets: for a snapshot made by hand, whose `objects`
    /// a feed's pass would have filled. `counts` is left as it is.
    #[cfg(any(test, feature = "test-support"))]
    pub fn recount_problems(&mut self) {
        let mut objects = ProblemObjects::from_problems(&self.problems, &self.settling);
        objects.add_grouped(self.grouped_external_secrets.iter());
        self.objects = Arc::new(objects);
    }

    /// Its problems without those still in their hold-down, which no tile counts yet. Borrowed:
    /// a large cluster's problems are not copied on every refresh.
    pub fn counted_problems(&self) -> impl Iterator<Item = &Problem> {
        let settling: std::collections::HashSet<&ProblemId> = self.settling.iter().collect();
        self.problems
            .iter()
            .filter(move |problem| !settling.contains(&problem.id))
    }

    /// The objects of `kind` with a counted problem, `None` when this pass could not read every
    /// kind they come from: a ScaledObject's problems are its own and its HPA's, and an
    /// ExternalSecret's depend on every External Secrets kind and its target Secret. An add-on's
    /// kind the cluster does not serve has none. Last values kept from an unreachable cluster are not
    /// a read.
    pub fn kind_problems(&self, kind: ObjectKind) -> Option<&KindTally> {
        if !matches!(
            self.availability,
            Availability::Checked | Availability::Partial
        ) {
            return None;
        }
        let read = |watched: WatchedKind| self.kind(watched).known(watched);
        let known = match kind {
            ObjectKind::HelmReleases => self.counts.get(ProblemCategory::HelmReleases).is_some(),
            ObjectKind::ScaledObjects => {
                read(WatchedKind::ScaledObjects)
                    && (*self.kind(WatchedKind::ScaledObjects) != KindCheck::Current
                        || *self.kind(WatchedKind::HorizontalPodAutoscalers) == KindCheck::Current)
            }
            // Its count waits for every External Secrets kind and every target it checks, as
            // the category's does: an ExternalSecret whose target could not be verified may be
            // failing unseen.
            ObjectKind::ExternalSecrets => {
                read(WatchedKind::ExternalSecrets)
                    && self.unverified.is_empty()
                    && self.counts.get(ProblemCategory::ExternalSecrets).is_some()
            }
            _ => read(watched_of(kind)),
        };
        known.then(|| self.objects.of_kind(kind))
    }

    /// This pass as the alert engine takes it.
    pub fn alert_snapshot(&self) -> ClusterSnapshot<'_> {
        match self.availability {
            Availability::Checked | Availability::Partial => ClusterSnapshot::Available {
                problems: &self.problems,
                unchecked: &self.unchecked,
                unverified: &self.unverified,
                partial: &self.partial,
                hidden: &self.hidden,
            },
            Availability::Starting | Availability::CannotBeChecked(_) => {
                ClusterSnapshot::Unavailable
            }
        }
    }

    /// Whether `other` says the same, whenever it was taken.
    fn same_as(&self, other: &Self) -> bool {
        self.availability == other.availability
            && self.kinds == other.kinds
            && self.problems == other.problems
            && self.suppressed == other.suppressed
            && self.hidden == other.hidden
            && self.suppressed_count == other.suppressed_count
            && self.unchecked == other.unchecked
            && self.unverified == other.unverified
            && self.partial == other.partial
            && self.settling == other.settling
            && self.objects == other.objects
            && self.checked == other.checked
            && self.grouped_external_secrets == other.grouped_external_secrets
            && self.counts == other.counts
            && self.metrics == other.metrics
            && self.held == other.held
            && self.capacity == other.capacity
            && self.unready_nodes == other.unready_nodes
            && self.pods == other.pods
            && self.inventory == other.inventory
            && self.rollouts == other.rollouts
            && self.version == other.version
    }
}

/// How often the feed acts. The default suits a real cluster; tests shorten it.
#[derive(Clone, Copy, Debug)]
pub struct TelemetryTiming {
    /// How often problems are judged again with no change, since their grace periods pass.
    pub evaluate_every: Duration,
    /// The shortest time between two passes, so a burst of events is one pass.
    pub evaluate_gap: Duration,
    /// How often node and pod metrics are read.
    pub metrics_every: Duration,
    /// How often Warning events and claims are listed.
    pub lists_every: Duration,
    /// The first delay after a failure.
    pub backoff_min: Duration,
    /// The longest delay after a failure.
    pub backoff_max: Duration,
    /// The longest one page of a list may take.
    pub list_timeout: Duration,
    /// The server-side timeout of a watch, in seconds.
    pub watch_timeout_secs: u32,
    /// How long a kind that lost its watch may keep its objects as current while it lists again.
    pub relist_recovery: Duration,
}

impl Default for TelemetryTiming {
    fn default() -> Self {
        Self {
            evaluate_every: Duration::from_secs(15),
            evaluate_gap: Duration::from_secs(1),
            metrics_every: crate::metrics::POLL_INTERVAL,
            lists_every: Duration::from_secs(30),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            list_timeout: Duration::from_secs(30),
            watch_timeout_secs: 290,
            relist_recovery: Duration::from_secs(60),
        }
    }
}

/// What the tasks of one feed share.
#[derive(Debug)]
struct Shared {
    stores: Mutex<Stores>,
    external_secrets_discovery: served::ExternalSecretsDiscoveryCache,
    metrics: Mutex<MetricsCheck>,
    version: Mutex<VersionCheck>,
    /// Something changed, so the next pass should run.
    dirty: Notify,
    /// Seconds a pod may stay Pending before it is a problem. Read on every pass.
    pending_after: AtomicU32,
    helm_pending_after: AtomicU32,
    gitops_after: AtomicU32,
    /// Seconds an autoscaler may stay at its limit before it is a problem. Read on every pass.
    at_limit_after: AtomicU32,
    /// The feed was stopped or dropped: a pass still judging publishes nothing.
    stopped: AtomicBool,
    #[cfg(test)]
    during_pass: problems::PassHook,
}

impl Shared {
    fn new(waits: ProblemWaits) -> Self {
        Self {
            stores: Mutex::default(),
            external_secrets_discovery: Default::default(),
            metrics: Mutex::default(),
            version: Mutex::default(),
            dirty: Notify::new(),
            helm_pending_after: AtomicU32::new(waits.helm_pending_after),
            gitops_after: AtomicU32::new(waits.gitops_after),
            pending_after: AtomicU32::new(waits.pending_after),
            at_limit_after: AtomicU32::new(waits.at_limit_after),
            stopped: AtomicBool::new(false),
            #[cfg(test)]
            during_pass: Default::default(),
        }
    }

    /// The waits in force now.
    fn waits(&self) -> ProblemWaits {
        ProblemWaits {
            helm_pending_after: self.helm_pending_after.load(Ordering::Relaxed),
            gitops_after: self.gitops_after.load(Ordering::Relaxed),
            pending_after: self.pending_after.load(Ordering::Relaxed),
            at_limit_after: self.at_limit_after.load(Ordering::Relaxed),
        }
    }

    fn stores(&self) -> MutexGuard<'_, Stores> {
        self.stores.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The stores at one moment, to read without holding up the watches.
    fn snapshot(&self) -> StoresSnapshot {
        self.stores().snapshot()
    }

    fn set_metrics(&self, check: MetricsCheck) {
        *self.metrics.lock().unwrap_or_else(PoisonError::into_inner) = check;
        self.dirty.notify_one();
    }

    fn set_version(&self, check: VersionCheck) {
        *self.version.lock().unwrap_or_else(PoisonError::into_inner) = check;
        self.dirty.notify_one();
    }

    fn version(&self) -> VersionCheck {
        self.version
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn metrics(&self) -> MetricsCheck {
        self.metrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// One cluster's running feed. Dropping it stops every task; [`Telemetry::stop`] also waits for
/// them to end.
#[derive(Debug)]
pub struct Telemetry {
    latest: watch::Receiver<Arc<TelemetrySnapshot>>,
    side: watch::Receiver<SideReads>,
    shared: Arc<Shared>,
    tasks: JoinSet<()>,
}

impl Telemetry {
    /// Starts the feed of `cluster` on `client`, a read client. Must run inside a tokio runtime.
    /// Its metrics poll records into `trends`, the cluster's history, and leaves it as it is when
    /// the feed stops. Every request goes through `requests`. Warning events, claims and pod usage
    /// are polled only while `demand` wants them.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        cluster: Arc<str>,
        client: kube::Client,
        target: Target,
        trends: Arc<Mutex<TrendStore>>,
        timing: TelemetryTiming,
        requests: RequestGate,
        waits: ProblemWaits,
        demand: watch::Receiver<SideDemand>,
        suppressions: crate::suppressions::Feed,
    ) -> Self {
        let shared = Arc::new(Shared::new(waits));
        let first = Arc::new(TelemetrySnapshot::starting(
            Arc::clone(&cluster),
            Timestamp::now(),
        ));
        let (sender, latest) = watch::channel(first);
        let (reads, side) = watch::channel(SideReads::default());
        let limiter = Arc::new(Semaphore::new(CONCURRENT_LISTS));

        let mut tasks = JoinSet::new();
        let polls = SideFeed {
            client: client.clone(),
            limiter: Arc::clone(&limiter),
            requests: requests.clone(),
            target: target.clone(),
            timing,
            reads: reads.clone(),
            demand,
        };
        tasks.spawn(polls.clone().run_warning_events());
        tasks.spawn(polls.clone().run_pending_claims());
        tasks.spawn(polls.run_pod_usage());
        let kind = KindFeed {
            client: client.clone(),
            shared: Arc::clone(&shared),
            limiter,
            requests: requests.clone(),
            target,
            timing,
        };
        tasks.spawn(kind.clone().run::<Pod>());
        tasks.spawn(kind.clone().run::<Node>());
        tasks.spawn(kind.clone().run::<Job>());
        tasks.spawn(kind.clone().run::<Deployment>());
        tasks.spawn(kind.clone().run::<StatefulSet>());
        tasks.spawn(kind.clone().run::<DaemonSet>());
        tasks.spawn(kind.clone().run::<ReplicaSet>());
        tasks.spawn(kind.clone().run::<HorizontalPodAutoscaler>());
        tasks.spawn(
            kind.clone()
                .run::<crate::problems::gitops::ArgoApplication>(),
        );
        tasks.spawn(
            kind.clone()
                .run::<crate::problems::gitops::FluxKustomization>(),
        );
        tasks.spawn(
            kind.clone()
                .run::<crate::problems::gitops::FluxHelmRelease>(),
        );
        tasks.spawn(kind.clone().run::<crate::problems::ScaledObject>());
        tasks.spawn(kind.clone().run::<crate::problems::NodePool>());
        tasks.spawn(kind.clone().run::<crate::problems::NodeClaim>());
        tasks.spawn(
            kind.clone()
                .run::<external_secrets::WatchedExternalSecret>(),
        );
        tasks.spawn(
            kind.clone()
                .run::<external_secrets::WatchedClusterExternalSecret>(),
        );
        tasks.spawn(kind.clone().run::<external_secrets::WatchedSecretStore>());
        tasks.spawn(
            kind.clone()
                .run::<external_secrets::WatchedClusterSecretStore>(),
        );
        tasks.spawn(kind.clone().run::<objects::HelmSecret>());
        tasks.spawn(kind.run::<objects::HelmConfigMap>());
        tasks.spawn(external_secrets::check_targets(
            client.clone(),
            requests.clone(),
            Arc::clone(&shared),
            timing
                .list_timeout
                .min(crate::external_secrets::READ_DEADLINE),
        ));
        tasks.spawn(read_version(
            client.clone(),
            requests.clone(),
            Arc::clone(&shared),
            timing.list_timeout,
        ));
        tasks.spawn(metrics::run(
            latest.clone(),
            client,
            requests,
            trends,
            Arc::clone(&shared),
            timing.metrics_every,
            reads,
        ));
        tasks.spawn(problems::run(
            cluster,
            Arc::clone(&shared),
            sender,
            timing,
            suppressions,
        ));
        Self {
            latest,
            side,
            shared,
            tasks,
        }
    }

    /// Judges problems against `waits` from the next pass, which runs now if they changed.
    pub(crate) fn set_waits(&self, waits: ProblemWaits) {
        let shared = &self.shared;
        let pending = shared
            .pending_after
            .swap(waits.pending_after, Ordering::Relaxed);
        let at_limit = shared
            .at_limit_after
            .swap(waits.at_limit_after, Ordering::Relaxed);
        let helm = shared
            .helm_pending_after
            .swap(waits.helm_pending_after, Ordering::Relaxed);
        let gitops = shared
            .gitops_after
            .swap(waits.gitops_after, Ordering::Relaxed);
        if gitops != waits.gitops_after
            || helm != waits.helm_pending_after
            || pending != waits.pending_after
            || at_limit != waits.at_limit_after
        {
            shared.dirty.notify_one();
        }
    }

    /// The most recent snapshot.
    pub fn latest(&self) -> Arc<TelemetrySnapshot> {
        self.latest.borrow().clone()
    }

    /// Warning events, claims and usage as last read.
    pub fn side_reads(&self) -> SideReads {
        self.side.borrow().clone()
    }

    /// Runs `discovery` for as long as this feed runs.
    fn follow_discovery(
        &mut self,
        discovery: KeptDiscovery,
        found: watch::Sender<KeptCoverage>,
        signal: board::ClusterSignal,
    ) {
        self.tasks.spawn(discovery.follow(found, signal));
    }

    /// Counts each change of this feed on `signal`, for as long as the feed runs.
    fn notify_changes(
        &mut self,
        signal: board::ClusterSignal,
        last_good: Arc<Mutex<Option<Arc<TelemetrySnapshot>>>>,
    ) {
        let (mut latest, mut side) = (self.latest.clone(), self.side.clone());
        self.tasks.spawn(async move {
            loop {
                let changed = tokio::select! {
                    changed = latest.changed() => changed,
                    changed = side.changed() => changed,
                };
                if changed.is_err() {
                    return;
                }
                let snapshot = latest.borrow().clone();
                if matches!(
                    snapshot.availability,
                    Availability::Checked | Availability::Partial
                ) {
                    *last_good
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(snapshot);
                }
                signal.bump();
            }
        });
    }

    /// Waits for a snapshot that differs from the last one seen. `false` if the feed has ended.
    pub async fn changed(&mut self) -> bool {
        self.latest.changed().await.is_ok()
    }

    /// Stops every task and waits until they have ended. Nothing is published once this has begun.
    pub async fn stop(mut self) {
        self.stop_publishing();
        self.tasks.shutdown().await;
    }

    /// Has a pass still judging publish nothing. Aborting its task is not enough: it ends only at
    /// its next await, which comes after it publishes.
    fn stop_publishing(&self) {
        self.shared.stopped.store(true, Ordering::Release);
        // A pass checks the flag and publishes under the channel's write lock, so this waits for
        // one that passed the check, and any later one sees the flag.
        drop(self.latest.borrow());
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        self.stop_publishing();
    }
}

/// Asks for the server's version once. A failure stays unknown until the feed starts again.
async fn read_version(
    client: kube::Client,
    requests: RequestGate,
    shared: Arc<Shared>,
    timeout: Duration,
) {
    let read = requests.run(crate::cluster::server_version(&client));
    let check = match tokio::time::timeout(timeout, read).await {
        Ok(Ok(version)) => VersionCheck::Known(version.git_version),
        Ok(Err(_)) | Err(_) => VersionCheck::Unknown,
    };
    shared.set_version(check);
}

/// Connects to `context` the way the manager does and starts a feed on that connection.
#[cfg(any(test, feature = "test-support"))]
pub async fn start_for_tests(
    kubeconfig: &kube::config::Kubeconfig,
    context: &str,
    trends: Arc<Mutex<TrendStore>>,
    timing: TelemetryTiming,
) -> Result<Telemetry, crate::cluster::ClusterError> {
    let (connection, _) =
        crate::cluster::connect_gated_and_check(kubeconfig, context, Duration::from_secs(30))
            .await?;
    let target = Target::of(kubeconfig, context);
    Ok(Telemetry::start(
        context.into(),
        connection.clients.read.clone(),
        target,
        trends,
        timing,
        RequestGate::default(),
        ProblemWaits::default(),
        watch::channel(SideDemand::EVERYTHING).1,
        Default::default(),
    ))
}

#[cfg(test)]
#[path = "kind_problems_tests.rs"]
mod kind_problems_tests;
