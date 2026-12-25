//! The bridge between a UI (or any other front end) and the core (ADR-0002).
//!
//! The core runs on its own multi-thread tokio runtime. Front ends send [`Command`]s (and the
//! requests behind the other methods) over unbounded queues (`core_queue`), so none is
//! lost to a full queue, and read [`Event`]s from a bounded queue ([`crate::events`]) that
//! keeps the latest state of each kind; both work with any executor, so a GPUI task can await
//! them directly. Nothing here blocks the caller.

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{oneshot, watch};

use crate::cluster::{ClusterId, ServerVersion};
use crate::credential::WriteCredential;
use crate::discovery::ClusterDiscovery;
use crate::exec::{ContextCheck, ContextWatch, ExecRequest, ExecSession, LaunchCheck};
use crate::helm::{HelmError, HelmOutput, HelmPin, HelmQuery};
use crate::kind_use::ObjectCount;
use crate::kubeconfig::ContextInfo;
use crate::logs::{
    Freshness, LogFilter, LogLines, LogOptions, LogSearch, LogSnapshot, LogSubject, LogTarget,
    PodSet, WorkloadPod,
};
use crate::manager::ClusterManager;
use crate::port_forward::{ForwardRequest, PortForward};
use crate::protection::{GatedClient, SessionUnlocks, WriteRefusal};
use crate::read::{KindId, ObjectDetail, ObjectEvents};
use crate::recheck::{ContextPin, RECHECK_EVERY};
use crate::settings::{Appearance, ClusterPin, Settings, WatchMode};
use crate::sign_in_click::SignInClick;
use crate::store::{Feed, KindSnapshot, SyncState};
use crate::view::{self, ViewQuery};
use crate::watch::HubRegistry;
use crate::write::WriteError;
use crate::yaml_schema::ObjectSchemas;

/// What the core needs to start. Usually built from [`crate::bootstrap::Bootstrap`].
#[derive(Debug, Clone)]
pub struct CoreConfig {
    /// Flint's config directory (`settings.toml`, `state.toml`).
    pub config_dir: PathBuf,
    /// Settings loaded at startup.
    pub settings: Settings,
    /// Why `settings.toml` could not be loaded at startup, if it could not.
    pub settings_error: Option<String>,
    /// Kubeconfig files from `KUBECONFIG` or `~/.kube/config`, in merge order. The settings'
    /// `kubeconfig_paths` are appended, and recomputed when settings change.
    pub kubeconfig_base: Vec<PathBuf>,
    /// The home directory, for `~` in the settings' `kubeconfig_paths`.
    pub home: Option<PathBuf>,
    /// Watch the kubeconfig files and `settings.toml`, and reload on change.
    pub watch_files: bool,
    /// Retry timings of the watch engine. Leave at the default; tests against a fake API
    /// server shorten them.
    pub watch_timing: WatchTiming,
}

/// How long the watch engine waits before retrying. The defaults suit real API servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchTiming {
    /// First wait after a broken watch or failed list; doubles up to `backoff_max`.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// First wait after a 403 or 404, which is retried a few times before it is believed.
    pub denied_backoff_min: Duration,
}

impl Default for WatchTiming {
    fn default() -> Self {
        WatchTiming {
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            denied_backoff_min: Duration::from_millis(500),
        }
    }
}

/// Requests from the front end.
#[derive(Debug, Clone)]
pub enum Command {
    /// Make a cluster the active one, connecting it if it is not connected. Selecting a cluster
    /// whose connection failed retries it. For the active one this answers no question about a
    /// changed definition: [`Self::ActivateShown`] does.
    Activate(ClusterId),
    /// [`Self::Activate`], only if the cluster is still on the slot `generation` and the definition
    /// `fingerprint` its [`ClusterSummary`] showed. A selected cluster whose definition changed
    /// waits for a person before it runs a program to sign in
    /// ([`crate::SafeErrorText::waits_for_connect`]): this never agrees to one not on show.
    ActivateShown {
        cluster: ClusterId,
        generation: u64,
        fingerprint: Option<u64>,
    },
    /// Ends the selected cluster's connection attempt and its automatic retries, if it is still
    /// the slot `generation`. It stays failed until selected or retried.
    CancelConnection { cluster: ClusterId, generation: u64 },
    /// Withdraws `cluster`'s Sign in click (home card or set view) while its run still waits for
    /// the sign-in slot: nothing starts, and the cluster asks for a sign-in again. Ignored once
    /// its program has started.
    CancelSignIn(ClusterId),
    /// Ends the sign-in queue with this id ([`CoreHandle::start_sign_ins`]) and forgets it: no
    /// cluster still waiting in it signs in. The one signing in now is withdrawn too, unless its
    /// program has started. Ignored once another queue took its place.
    StopSignInQueue(u64),
    /// Stops everything Flint runs for a cluster in the foreground (watches, retries, log
    /// streams, port-forwards, clients). Nothing connects its slot again until it is selected or
    /// a set with it is opened. A cluster its saved choice alone keeps watching goes on being
    /// watched in the background, with its saved choice and background sign-in; any other loses
    /// its keep-watching consent and its choice for the session to keep it watching. Shells are
    /// the front end's to end.
    DisconnectCluster(ClusterId),
    /// Trust a cluster at `server` (`Some`), or stop trusting it (`None`), in `settings.toml`
    /// (ADR-0015). `server` is the URL the user confirmed; if the context no longer points there,
    /// nothing is written and an error is reported.
    ///
    /// `request` numbers the request among the context's Trust and Stop Trusting requests;
    /// [`CoreHandle::trust`] and [`CoreHandle::untrust`] take it from the session's state, so
    /// use those rather than sending this yourself.
    SetTrusted {
        cluster: ClusterId,
        server: Option<String>,
        request: u64,
    },
    /// Reload the kubeconfig files now.
    ReloadKubeconfig,
    /// Set the watch mode and write it to `settings.toml` (ADR-0008). `cluster: None` sets the
    /// global mode; `Some` sets that cluster's override, and `mode: None` then removes the
    /// override. The change applies at once and arrives back as `Event::SettingsChanged`.
    SetWatchMode {
        cluster: Option<ClusterId>,
        mode: Option<WatchMode>,
    },
    /// Set the custom name shown for `cluster` (`None` removes it) and write it to
    /// `settings.toml`. Display only. The change arrives back as `Event::SettingsChanged`.
    SetClusterName {
        cluster: ClusterId,
        name: Option<String>,
    },
    /// Pin or unpin a context in the cluster sidebar.
    SetClusterPinned { cluster: ClusterId, pinned: bool },
    /// Set the colour tag of `cluster` at `server` (`None` removes it) and write it to
    /// `settings.toml`. Cosmetic. The change arrives back as `Event::SettingsChanged`.
    SetClusterTag {
        cluster: ClusterId,
        server: String,
        tag: Option<crate::settings::ClusterTag>,
    },
    /// Set the appearance (light, dark, or following macOS) and write it to `settings.toml`. The
    /// change arrives back as `Event::SettingsChanged`.
    SetAppearance(Appearance),
    /// Set the base text size in pixels (kept within `settings::TEXT_SIZE_RANGE`) and write it to
    /// `settings.toml`. The change arrives back as `Event::SettingsChanged`.
    SetTextSize(u32),
    /// Turn desktop notifications on or off and write it to `settings.toml`. The change arrives
    /// back as `Event::SettingsChanged`.
    SetDesktopNotifications(bool),
    /// Set whether `cluster` at `server` posts desktop alerts (`None` follows the global setting)
    /// and write it to `settings.toml`. The change arrives back as `Event::SettingsChanged`.
    SetClusterAlerts {
        cluster: ClusterId,
        server: String,
        enabled: Option<bool>,
    },
    /// The namespaces the user filters `cluster` on (empty: all). When the user may not list a
    /// kind in all namespaces, it is listed in these one by one; without a filter, in the
    /// context's default namespace, else in every namespace the user can list. The filter
    /// itself is applied by the front end and is not stored by the core.
    SetNamespaceFilter {
        cluster: ClusterId,
        namespaces: Vec<String>,
    },
    /// Set one threshold, for every cluster (`cluster: None`) or one context at one server, and
    /// write it to `settings.toml`. `value: None` clears it. A value out of range is reported as
    /// [`Event::Error`] and changes nothing. The change arrives back as `Event::SettingsChanged`.
    SetThreshold {
        cluster: Option<ClusterPin>,
        metric: crate::thresholds::ThresholdMetric,
        value: Option<u32>,
    },
    /// Set the lines each log session keeps and write it to `settings.toml`. Sessions opened
    /// afterwards use it. The change arrives back as `Event::SettingsChanged`.
    SetLogBufferLines(u32),
    /// Set the MiB each log session's lines may take and write it to `settings.toml`. Sessions
    /// opened afterwards use it. The change arrives back as `Event::SettingsChanged`.
    SetLogBufferMib(u32),
    /// Keep exactly these clusters (2 to 5, or none to clear) connected and watched beside the
    /// active one. Each reports its connection as [`Event::ConnectionChanged`], and
    /// [`CoreHandle::running_set`] says more. Removed members' watches stop. A list that cannot
    /// be a set changes nothing and is reported as [`Event::Error`]. Grants no write access.
    SetRunningSet(Vec<ClusterId>),
    /// Keep watching `cluster` in the background (ADR-0012), or stop (`definition: None`).
    /// `definition` is the [`KeepWatchView::definition`](crate::keep_watching::KeepWatchView)
    /// the request was made on: if the context has changed since, nothing is written and an
    /// error is reported. This never lets an exec plugin run: that takes
    /// [`Command::ApproveKeepWatching`].
    SetKeepWatching {
        cluster: ClusterId,
        definition: Option<u64>,
    },
    /// The person turned on `cluster`'s background sign-in toggle
    /// ([`CoreHandle::offer_keep_watching`]): its plugin may run in the background. For the saved
    /// choice the consent is saved with the cluster's entry and holds across restarts while its
    /// definition and program stay the same; for the session's, it ends when the app quits.
    /// Accepted once, for the definition the toggle showed.
    ApproveKeepWatching(crate::keep_watching::PluginApproval),
    /// Turns the background sign-in toggle off: no new launch, its background watch stops, and
    /// its saved consent is removed from the settings.
    RevokeBackgroundSignIn(ClusterId),
    /// Keep watching `cluster` for the running session only, over its saved choice, or use the
    /// saved choice again. Never written. Turning it on runs no exec plugin until its background
    /// sign-in toggle is turned on, as for [`Command::SetKeepWatching`].
    SetSessionKeepWatching {
        cluster: ClusterId,
        choice: crate::keep_watching::SessionKeepWatching,
    },
}

/// What a member of the running set is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberStatus {
    Connecting,
    Live,
    /// Its watches lost contact and none has synced again.
    Reconnecting {
        error: crate::SafeErrorText,
    },
    /// Not retried until the cluster is selected.
    SignInNeeded {
        reason: crate::SafeErrorText,
    },
    /// Retried after a backoff, unless `next` asks for the person.
    Failed {
        error: crate::SafeErrorText,
        next: FailedNext,
    },
}

/// What brings back a member of the running set whose connection failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedNext {
    /// Trying again, which the backoff does by itself ([`CoreHandle::retry_member`]).
    Retry,
    /// Its sign-in runs a program that nothing the person agreed to lets run now.
    SignIn,
    /// Selecting it: its connection was ended until then.
    Select,
}

/// One member of the running set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberReport {
    pub cluster: ClusterId,
    pub status: MemberStatus,
    /// A kubeconfig file that defines it can't be read: what runs goes on and nothing new starts.
    pub paused: bool,
}

/// Why a pin stayed out of a set being opened. It gets no request, watch or plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftOutReason {
    Removed,
    Paused,
    Provisional,
    Changed,
}

impl LeftOutReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Removed => "Removed",
            Self::Paused => "Paused",
            Self::Provisional => "Provisional",
            Self::Changed => "Changed",
        }
    }
}

/// A pin left out of a set being opened, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftOutMember {
    pub context: ClusterId,
    pub reason: LeftOutReason,
}

/// The answer to opening a set. With too few eligible pins, `members` is empty and the running
/// set did not change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenedSet {
    pub members: Vec<AdmittedMember>,
    pub left_out: Vec<LeftOutMember>,
}

/// A running-set member as the core admitted it: its context, at the exact server it was checked
/// on. Whatever comes from a set carries this, and is refused once the context has left that
/// server, even if it later comes back. Grants nothing on the write path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedMember {
    pub(crate) pin: ClusterPin,
    pub(crate) at: ContextPin,
    /// [`ClusterSummary::endpoint`] when admitted.
    pub(crate) endpoint: u64,
}

impl AdmittedMember {
    pub fn context(&self) -> &str {
        &self.pin.context
    }

    pub fn server(&self) -> &str {
        &self.pin.server
    }

    pub fn pin(&self) -> &ClusterPin {
        &self.pin
    }

    /// The fingerprint of the context's whole definition when admitted
    /// ([`ClusterSummary::fingerprint`]): what the member's rows were read on. `None` when it had
    /// no confirmed definition.
    pub fn fingerprint(&self) -> Option<u64> {
        self.at.definition()
    }

    /// Whether `summary`, if confirmed, still shows the endpoint this member was admitted on. A
    /// context moved and put back has the same URL but another endpoint number.
    pub fn same_endpoint(&self, summary: &ClusterSummary) -> bool {
        !summary.confirmed || summary.endpoint == self.endpoint
    }

    /// What a log session on `cluster` is pinned to: stale for any context but this member's.
    pub(crate) fn log_pin(&self, cluster: &str) -> ContextPin {
        if self.context() == cluster {
            self.at.clone()
        } else {
            ContextPin::stale()
        }
    }

    /// Whether `pin`, read with a client of `cluster`, is the exact definition admitted.
    pub(crate) fn holds(&self, cluster: &str, pin: &ContextPin) -> bool {
        self.context() == cluster && self.at == *pin
    }
}

/// A tab showing no server is still a specific expectation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServerExpectation {
    Current,
    Shown(Option<String>),
}

impl From<Option<Option<String>>> for ServerExpectation {
    fn from(server: Option<Option<String>>) -> Self {
        server.map_or(Self::Current, Self::Shown)
    }
}

/// Requests that carry a reply channel or come from a [`Subscription`].
pub(crate) enum Request {
    /// Each cluster's keep-watching toggle.
    KeepWatching {
        reply: oneshot::Sender<
            std::collections::BTreeMap<ClusterId, crate::keep_watching::KeepWatchView>,
        >,
    },
    /// An offer to turn on `cluster`'s background sign-in, for the definition named `shown`.
    OfferKeepWatching {
        cluster: ClusterId,
        shown: u64,
        /// What its approval is for.
        origin: crate::keep_watching::ApprovalOrigin,
        /// How many times the cluster's grant was ended when the offer was asked for: an Off
        /// after the click refuses its approval.
        revocations: u64,
        /// Whether the view clicked showed the choice saved on, if known.
        saved: Option<bool>,
        reply: oneshot::Sender<Result<crate::keep_watching::PluginOffer, String>>,
    },
    /// An offer to turn on `cluster`'s background sign-in from a Settings row, for the
    /// definition named `shown`, given with the Save that turns keep watching on.
    OfferSettingsSignIn {
        cluster: ClusterId,
        shown: u64,
        reply: oneshot::Sender<Result<crate::keep_watching::PluginOffer, String>>,
    },
    /// Each member of the running set and its state.
    RunningSet {
        reply: oneshot::Sender<Vec<MemberReport>>,
    },
    /// The connection of each context a write could be asked for on now.
    ConnectionIdentities {
        reply: oneshot::Sender<std::collections::BTreeMap<ClusterId, ConnectionIdentity>>,
    },
    /// One context's connection, as `ConnectionIdentities` would give it.
    ConnectionIdentityOf {
        cluster: ClusterId,
        reply: oneshot::Sender<Option<ConnectionIdentity>>,
    },
    /// Makes the running set exactly these pins, or changes nothing if any does not hold.
    AdmitRunningSet {
        pins: Vec<ClusterPin>,
        reply: oneshot::Sender<Result<Vec<AdmittedMember>, String>>,
    },
    /// What [`CoreHandle::preview_drawn_member`] asks, changing nothing.
    PreviewDrawnMember {
        pin: ClusterPin,
        drawn: ConnectionIdentity,
        reply: oneshot::Sender<Result<OpenedSet, String>>,
    },
    /// Makes the running set the pins that can join now, and says why the others can't.
    OpenRunningSet {
        pins: Vec<ClusterPin>,
        reply: oneshot::Sender<Result<OpenedSet, String>>,
    },
    /// Classify pins for a dashboard without changing the running set.
    DashboardMembers {
        set: crate::cluster_sets::ClusterSet,
        reply: oneshot::Sender<OpenedSet>,
    },
    /// What `OpenRunningSet` would do with these pins now, changing nothing.
    PreviewRunningSet {
        pins: Vec<ClusterPin>,
        /// With it, one connection per pin: a context no longer on its own stays out.
        drawn: Option<Vec<Option<ConnectionIdentity>>>,
        reply: oneshot::Sender<Result<OpenedSet, String>>,
    },
    /// Why `member` no longer stands for its context, or `None`. Never contacts the server.
    CheckMember {
        member: AdmittedMember,
        reply: oneshot::Sender<Option<String>>,
    },
    /// Keeps the open set's `members` watched, each at the definition and route the set admitted
    /// it on, in one settings write ([`CoreHandle::watch_set`]).
    WatchSet {
        members: Vec<AdmittedMember>,
        /// How many times each member's grant was ended when asked: an Off since refuses it.
        revoked: std::collections::HashMap<ClusterId, u64>,
        reply: oneshot::Sender<crate::keep_watching::SetWatchOutcome>,
    },
    /// Connects `member` again now if its connection failed ([`CoreHandle::retry_member`]).
    RetryMember {
        member: AdmittedMember,
        definition: Option<u64>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Signs `member` in once, now, if it is still on the definitions the view showed
    /// ([`CoreHandle::sign_in_member`]).
    SignInMember {
        member: AdmittedMember,
        definition: Option<u64>,
        shown: Option<u64>,
        /// When the person clicked: the sign-in window runs from here.
        clicked: SignInClick,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Signs `cluster`, kept watching, in once, now, if it is still at `server` on the
    /// definitions its home card showed ([`CoreHandle::sign_in_watched`]).
    SignInWatched {
        cluster: ClusterId,
        server: String,
        definition: Option<u64>,
        shown: Option<u64>,
        /// How many times its grant had been ended when clicked.
        revoked: u64,
        /// When the person clicked: the sign-in window runs from here.
        clicked: SignInClick,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Signs watched clusters in one after another ([`CoreHandle::start_sign_ins`]), each with
    /// how many times its grant had been ended when clicked.
    StartSignIns {
        targets: Vec<(crate::keep_watching::SignInTarget, u64)>,
        clicked: SignInClick,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Agrees to the next runs a sign-in queue asks for ([`CoreHandle::allow_sign_ins`]).
    AllowSignIns {
        queue: u64,
        targets: Vec<crate::keep_watching::SignInTarget>,
        clicked: SignInClick,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Connects the slots of `targets` for a fleet action, without selecting any
    /// ([`CoreHandle::connect_fleet`]), each with how many times it was disconnected when asked.
    ConnectFleet {
        targets: Vec<(crate::fleet_connect::FleetConnectTarget, u64)>,
        reply: oneshot::Sender<
            Result<crate::fleet_connect::FleetOpened, crate::fleet_connect::FleetConnectRefusal>,
        >,
    },
    /// Takes a cluster of that connection back in, left out `seen` times by then
    /// ([`FleetConnection::take_back`]).
    ///
    /// [`FleetConnection::take_back`]: crate::fleet_connect::FleetConnection::take_back
    TakeBackFleet {
        connection: u64,
        cluster: ClusterId,
        seen: u64,
    },
    /// The first of `clusters` without a connection of that kind ([`FleetHold`]).
    ///
    /// [`FleetHold`]: crate::fleet_connect::FleetHold
    FleetLost {
        connection: Option<u64>,
        clusters: Vec<ClusterId>,
        reply: oneshot::Sender<Option<ClusterId>>,
    },
    /// Signs clusters of that connection in ([`FleetConnection::sign_in`]), each with how many
    /// times its grant had been ended when clicked.
    ///
    /// [`FleetConnection::sign_in`]: crate::fleet_connect::FleetConnection::sign_in
    SignInFleet {
        connection: u64,
        targets: Vec<(crate::keep_watching::SignInTarget, u64)>,
        clicked: SignInClick,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// The read client of `member`, checked in the same step.
    MemberClient {
        member: AdmittedMember,
        pin: Option<ReadPin>,
        reply: oneshot::Sender<Result<kube::Client, String>>,
    },
    /// Reload the kubeconfig files, and say when that is done.
    ReloadKubeconfig {
        reply: oneshot::Sender<bool>,
    },
    /// Write these settings in order, and say how that went.
    WriteSettings {
        writes: Vec<crate::settings::SettingsWrite>,
        /// How many times the grant of each cluster turned on with consent was ended, when asked.
        revoked: std::collections::HashMap<ClusterId, u64>,
        reply: oneshot::Sender<Result<Arc<crate::Settings>, String>>,
    },
    /// Save this proxy setting, put it in use and connect everything again on it.
    ApplyProxy {
        setting: crate::settings::ProxySetting,
        /// The saved proxy the change was reviewed over.
        expected: crate::settings::ProxySetting,
        reply: oneshot::Sender<Result<ProxyApplied, String>>,
    },
    /// Activates `cluster` only if it is still the slot and definition given, in the same step.
    ActivatePinned {
        cluster: ClusterId,
        pin: ReadPin,
        generation: u64,
        /// How many times `cluster` was disconnected when this was asked for.
        asked: u64,
        reply: oneshot::Sender<Result<(), ActivationRefused>>,
    },
    Subscribe {
        id: u64,
        cluster: ClusterId,
        kind: KindId,
    },
    /// [`Self::Subscribe`] for a running-set member: nothing starts unless it still holds.
    SubscribeMember {
        id: u64,
        cluster: ClusterId,
        member: AdmittedMember,
        kind: KindId,
        feed: crate::watch::MemberFeed,
    },
    Unsubscribe {
        id: u64,
    },
    OpenNamespaceRequests {
        cluster: ClusterId,
        reply: oneshot::Sender<
            Option<watch::Receiver<Arc<crate::namespace_summary::NamespaceRequests>>>,
        >,
    },
    OpenNamespaceProblems {
        cluster: ClusterId,
        reply: oneshot::Sender<
            Option<watch::Receiver<Arc<crate::namespace_summary::NamespaceProblemCounts>>>,
        >,
    },
    /// An overview of `cluster` is showing, only if `cluster` is still the slot `generation`.
    OpenOverviewOn {
        id: u64,
        cluster: ClusterId,
        generation: u64,
        /// True while the overview is registered on that slot.
        live: watch::Sender<bool>,
    },
    CloseOverview {
        id: u64,
    },
    FetchObject {
        cluster: ClusterId,
        kind: KindId,
        namespace: Option<String>,
        name: String,
        /// Set for a row of a running set: checked before a client is taken.
        member: Option<AdmittedMember>,
        reply: oneshot::Sender<Result<Arc<ObjectDetail>, String>>,
    },
    /// The events about one object, without the object.
    FetchObjectEvents {
        cluster: ClusterId,
        namespace: Option<String>,
        uid: String,
        /// Set for a row of a running set: checked before a client is taken.
        member: Option<AdmittedMember>,
        reply: oneshot::Sender<Result<ObjectEvents, String>>,
    },
    /// The OpenAPI v3 schemas of `api_version`, for the editor's inline validation.
    FetchSchemas {
        cluster: ClusterId,
        api_version: String,
        /// Set for a row of a running set: checked before a client is taken.
        member: Option<AdmittedMember>,
        reply: oneshot::Sender<Result<Arc<ObjectSchemas>, String>>,
    },
    /// The cluster's read client, refused unless the context still matches `pin` and is not
    /// paused.
    PinnedClient {
        cluster: ClusterId,
        pin: ReadPin,
        reply: oneshot::Sender<Result<kube::Client, PinnedReadError>>,
    },
    /// One object, no events, refused unless the context still matches `pin`.
    FetchPinnedObject {
        through: crate::compare::ReadThrough,
        cluster: ClusterId,
        pin: ReadPin,
        kind: KindId,
        namespace: Option<String>,
        name: String,
        reply: oneshot::Sender<Result<Arc<ObjectDetail>, String>>,
    },
    Discovery {
        cluster: ClusterId,
        reply: oneshot::Sender<Option<Arc<ClusterDiscovery>>>,
    },
    WatchedKinds {
        cluster: ClusterId,
        reply: oneshot::Sender<Vec<(KindId, Feed)>>,
    },
    OpenLogs {
        id: u64,
        cluster: ClusterId,
        /// The server the session is for, as the context showed it when the tab opened (its
        /// label); `Current` for whatever the context shows when the core takes the request.
        server: ServerExpectation,
        /// Set for a running set's tab: the session is pinned to what was admitted.
        member: Option<AdmittedMember>,
        /// What the tab's object was read on, when the session must be on exactly that.
        read_on: Option<ReadOn>,
        /// How many times `cluster` had been disconnected when the tab asked.
        disconnects: u64,
        subject: LogSubject,
        read: crate::logs::SessionRead,
        snapshots: watch::Sender<Arc<LogSnapshot>>,
        paused: watch::Receiver<bool>,
        /// Registered when the session was opened, so whether it is shown counts from the
        /// start; the session keeps it while it runs.
        budget: crate::logs::Budgeted,
        /// Requests to read one failed stream of a workload session again.
        retries: crate::logs::RetryReceiver,
    },
    CloseLogs {
        id: u64,
    },
    /// Start recording a target ([`crate::CoreHandle::start_recording`]).
    StartRecording {
        cluster: ClusterId,
        /// What the caller read `target` on: anything else refuses the start.
        read: RecordingRead,
        namespace: String,
        target: crate::recordings::RecordingTarget,
        reply: oneshot::Sender<Result<crate::recordings::RecordingId, String>>,
    },
    /// Record what automatic recording did not ([`crate::CoreHandle::record_unrecorded`]).
    RecordUnrecorded {
        cluster: ClusterId,
        /// The whole definition it was found failing on: anything else refuses the start.
        definition: u64,
        namespace: String,
        target: crate::recordings::RecordingTarget,
        reply: oneshot::Sender<Result<crate::recordings::RecordingId, String>>,
    },
    /// End a running recording ([`crate::CoreHandle::stop_recording`]).
    StopRecording {
        id: crate::recordings::RecordingId,
        reply: oneshot::Sender<bool>,
    },
    /// Star or unstar a recording ([`crate::CoreHandle::star_recording`]).
    StarRecording {
        id: crate::recordings::RecordingId,
        starred: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Delete a recording that is not running ([`crate::CoreHandle::delete_recording`]).
    DeleteRecording {
        id: crate::recordings::RecordingId,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Read a recording back ([`crate::CoreHandle::read_recording`]): from, to, and the most
    /// rows of each kind.
    ReadRecording {
        id: crate::recordings::RecordingId,
        range: (i64, i64, usize),
        reply: oneshot::Sender<Result<crate::recordings::Contents, String>>,
    },
    /// Ask the recordings store ([`crate::CoreHandle::query_recordings`]), reading only.
    QueryRecordings {
        query: crate::recordings::Query,
        reply: oneshot::Sender<Result<crate::recordings::Answer, String>>,
    },
    /// The cluster's client, if it is connected. For sessions, which run on their own tasks.
    Client {
        cluster: ClusterId,
        reply: oneshot::Sender<Option<kube::Client>>,
    },
    /// The cluster's client for an action that changes the cluster or runs code in it, if the
    /// cluster is connected and not protected (ADR-0015). Every such action asks through this.
    /// Answered with the context's pin, read in the same step as the client, which a session
    /// started with it is pinned to.
    WriteClient {
        cluster: ClusterId,
        /// The server the session is for (its tab's), if it names one: refused if the context
        /// shows another.
        server: ServerExpectation,
        /// Set for a chosen command: refused unless the context is still on it.
        on: Option<SlotBinding>,
        reply: oneshot::Sender<Result<(GatedClient, ContextPin), WriteRefusal>>,
    },
    /// [`Self::WriteClient`] for one request of a reviewed write: also the credential of the same
    /// connection as the client.
    BoundWriteClient {
        cluster: ClusterId,
        server: ServerExpectation,
        /// Set for a request on behalf of a view: refused unless the context is still on it.
        on: Option<SlotBinding>,
        reply: oneshot::Sender<Result<BoundWriteClient, WriteError>>,
    },
    /// What the write gate says now about `cluster` as pinned at `pin`, for a session about to
    /// run a command.
    CheckWriteGate {
        cluster: ClusterId,
        pin: ContextPin,
        /// As in [`Self::WriteClient`].
        on: Option<SlotBinding>,
        reply: oneshot::Sender<Result<(), WriteRefusal>>,
    },
    /// [`Self::CheckWriteGate`] for a write, which also needs the definition pinned at `pin`.
    CheckWritePin {
        cluster: ClusterId,
        pin: ContextPin,
        reply: oneshot::Sender<Result<(), WriteError>>,
    },
    /// Admits a port-forward on the cluster's current connection.
    AdmitForward {
        cluster: ClusterId,
        server: ServerExpectation,
        /// The slot it was asked for on ([`ForwardRequest::on`]).
        ///
        /// [`ForwardRequest::on`]: crate::port_forward::ForwardRequest::on
        on: Option<SlotBinding>,
        /// What it forwards, as a proxy change's report names it.
        target: String,
        admitted: Option<Arc<AdmittedMember>>,
        reply: oneshot::Sender<Result<crate::port_forward::ForwardGrant, WriteError>>,
    },
    /// Whether admitted forward `id` may carry on, or waits to be bound again after a proxy
    /// change. Answered from memory.
    CheckForward {
        id: u64,
        reply: oneshot::Sender<Result<(), crate::port_forward::DialError>>,
    },
    /// Why a session opened on `cluster` at `pin` must end (the context was re-pointed or
    /// removed since), or `None`. Never contacts the server.
    CheckContext {
        cluster: ClusterId,
        pin: ContextPin,
        reply: oneshot::Sender<Option<String>>,
    },
    /// The pin of a Helm view opening on `cluster` now, whether or not it can read yet.
    HelmPin {
        cluster: ClusterId,
        reply: oneshot::Sender<HelmPin>,
    },
    /// A new pin for the Helm view on `cluster` whose pin `old` a disconnect ended.
    HelmPinAgain {
        cluster: ClusterId,
        old: HelmPin,
        member: Option<AdmittedMember>,
        reply: oneshot::Sender<Result<HelmPin, HelmError>>,
    },
    /// The read client a Helm read on `cluster` at `pin` uses, if it may go on.
    HelmClient {
        cluster: ClusterId,
        pin: HelmPin,
        member: Option<AdmittedMember>,
        reply: oneshot::Sender<Result<kube::Client, HelmError>>,
    },
}

impl Request {
    /// Whether answering it binds a sign-in to the program its command runs now, which takes
    /// knowing the `PATH` it is found on ([`crate::env_path`]).
    pub(crate) fn seals_a_program(&self) -> bool {
        matches!(
            self,
            Request::OfferKeepWatching { .. }
                | Request::OfferSettingsSignIn { .. }
                | Request::SignInMember { .. }
                | Request::SignInWatched { .. }
                | Request::StartSignIns { .. }
                | Request::AllowSignIns { .. }
                | Request::SignInFleet { .. }
        )
    }

    /// Whether it selects a cluster or opens a cluster set, which may take over a slot connected
    /// for a fleet action. None of these is answered with a client.
    pub(crate) fn chooses_clusters(&self) -> bool {
        matches!(
            self,
            Self::ActivatePinned { .. }
                | Self::AdmitRunningSet { .. }
                | Self::OpenRunningSet { .. }
        )
    }
}

/// The client for one request of a reviewed write, its context's pin, and its connection's
/// credential, all read in one step.
pub(crate) type BoundWriteClient = (GatedClient, ContextPin, WriteCredential, Option<String>);

/// Connection state of one cluster.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionState {
    /// Nothing has been tried yet. No network traffic happens until a cluster is activated.
    #[default]
    Disconnected,
    Connecting,
    Connected(ServerVersion),
    /// Why it failed, as safe to show ([`crate::cluster::ClusterError::summary`]).
    Failed(crate::SafeErrorText),
    /// Paused with no connection: the core starts none until a kubeconfig file that may define
    /// this cluster can be read. Nothing went wrong with the connection, and the load that ends
    /// the pause clears this. A context that is not paused never shows it.
    AwaitingConfirmation,
}

/// What a sign-in that may prompt waits for: one such sign-in runs at a time, and none beside a
/// background sign-in (ADR-0022).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInWait {
    /// The sign-in of this cluster, going now. It may be the waiting cluster's own earlier one.
    Behind(ClusterId),
    /// Background sign-ins already going, which their own deadline ends.
    Background,
}

/// How the selected cluster's connection has been going since it was selected or last retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionProgress {
    pub cluster: ClusterId,
    /// The slot it is for ([`ClusterSummary::generation`]).
    pub generation: u64,
    /// When the first attempt started.
    pub since: std::time::Instant,
    /// Automatic retries scheduled so far.
    pub retries: u32,
    /// When the next automatic retry starts, if one is waiting.
    pub next_retry: Option<std::time::Instant>,
    /// The sign-in command the attempt waits for now, before the server is asked anything.
    pub sign_in: Option<RunningSignIn>,
}

/// A sign-in command that runs now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningSignIn {
    /// Its program's file name ([`crate::redact::command_name`]), never its arguments. None if
    /// the kubeconfig's command does not tell them apart.
    pub program: Option<String>,
}

/// A cluster as the sidebar shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterSummary {
    pub info: ContextInfo,
    pub state: ConnectionState,
    /// The core's slot for the context: a new one (re-pointed or otherwise changed, back after
    /// being removed) has a higher generation. What came from an older one (its discovery, a
    /// session opened on it) belongs to a cluster that is gone, whatever lists a front end skipped
    /// (#255).
    pub generation: u64,
    /// The context's confirmed definition. A move changes it, even one a later reload undoes;
    /// an edit that keeps the server (a rotated token, a namespace) does not.
    pub definition: u64,
    /// The same for the endpoint: an edit that only adds or drops a trailing slash keeps it, as
    /// it keeps a log session running (a shell, which the write gate checks, ends).
    pub endpoint: u64,
    /// The hash of the context's whole definition, the slot was built from: its cluster, user,
    /// exec plugin and TLS settings ([`crate::cluster::context_fingerprint`]). Unlike
    /// [`Self::definition`], another user or token on the same server changes it. `None` when
    /// the definition could not be read whole.
    pub fingerprint: Option<u64>,
    /// Moves when nothing confirmed or reviewed before may be written any more on this context:
    /// a disconnect, or a fallback showing another server. Never goes back.
    pub write_epoch: u64,
    /// A load confirmed the server shown. Otherwise it may be a fallback, showing only while a
    /// kubeconfig file before it can't be read.
    pub confirmed: bool,
    /// A kubeconfig file that can't be read could still change this definition, so the write gate
    /// refuses every write. Not the opposite of `confirmed`: a confirmed server can be provisional
    /// again while a file is unreadable.
    pub provisional: bool,
    /// The core starts nothing new on this context: its definition differs from the confirmed
    /// one, or only an unreadable file still defines it. A first-seen context is never paused.
    pub paused: bool,
}

impl ClusterSummary {
    /// What a read opened on this cluster now stays pinned to.
    pub fn read_pin(&self) -> ReadPin {
        ReadPin {
            definition: self.definition,
            server: self.info.server.clone(),
        }
    }

    /// What a session opened on this cluster now is on ([`ReadOn`]); `None` without a server or a
    /// whole definition.
    pub fn read_on(&self) -> Option<ReadOn> {
        Some(ReadOn {
            server: self.info.server.clone()?,
            definition: self.definition,
            fingerprint: self.fingerprint?,
        })
    }

    /// What a manual recording start of the object with `uid` (`None` for a label selector)
    /// read on this cluster now is bound to; `None` without a server or a whole definition, on
    /// which nothing is recorded.
    pub fn recording_read(&self, uid: Option<String>) -> Option<RecordingRead> {
        Some(RecordingRead {
            server: self.info.server.clone()?,
            definition: self.definition,
            fingerprint: self.fingerprint?,
            uid,
        })
    }

    /// The slot and definition a view of this cluster shows now.
    pub fn slot_binding(&self) -> SlotBinding {
        SlotBinding {
            generation: self.generation,
            definition: self.definition,
        }
    }

    /// Which connection of this context a write's dialogs are about now; `None` while no write
    /// could be asked for on it (provisional or paused).
    pub fn connection_identity(&self) -> Option<ConnectionIdentity> {
        (!self.provisional && !self.paused).then(|| ConnectionIdentity {
            generation: self.generation,
            definition: self.definition,
            endpoint: self.endpoint,
            write_epoch: self.write_epoch,
            server: self.info.server.clone(),
        })
    }
}

/// Which connection of a context a write was reviewed or confirmed on. The core's counters only
/// go up, so a context moved and put back, or disconnected and connected again, never compares
/// equal to what it was before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionIdentity {
    generation: u64,
    definition: u64,
    endpoint: u64,
    /// Moves on a disconnect: what was reviewed before it is never written after it.
    write_epoch: u64,
    server: Option<String>,
}

/// The slot and definition of a context a view shows ([`ClusterSummary::generation`] and
/// [`ClusterSummary::definition`]). A request sent on the view's behalf is refused, before any
/// client is built, unless the context is still on both: the same URL under another user is
/// another definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SlotBinding {
    pub generation: u64,
    pub definition: u64,
}

/// A context's identity when a read-only view opened on it: its confirmed definition and exact
/// server. A move changes the definition even if a later reload puts the server back. Grants
/// nothing on the write path: a write about what the view read can only be narrowed to it
/// ([`CoreHandle::review_write_on`]), and is gated as any other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadPin {
    pub definition: u64,
    pub server: Option<String>,
}

/// What a log session's object was read on: the context's exact server, its confirmed definition
/// and the fingerprint of its whole definition ([`ClusterSummary::fingerprint`]). A session opened
/// on it ([`CoreHandle::open_logs_read`]) ends at once, reading nothing, unless the context is
/// still on all three when the core takes the request, in the same step that pins the session:
/// another user, token, exec plugin or TLS setting on the same server is not what was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOn {
    pub server: String,
    pub definition: u64,
    pub fingerprint: u64,
}

/// What a manual recording start was read on (ADR-0018): the context's exact server, its
/// confirmed definition, the fingerprint of its whole definition ([`ClusterSummary::fingerprint`])
/// and the uid of the workload or pod as read. The core refuses the start unless the context is
/// still on all of them and the object still has that uid, and then records only that object: a
/// context given another user, token, exec plugin or TLS setting on the same server and proxy,
/// or a name another object took meanwhile, is not what was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingRead {
    pub server: String,
    pub definition: u64,
    pub fingerprint: u64,
    /// The uid of the workload or pod. `None` only for a label selector, which names no one
    /// object; a workload or pod without one is refused.
    pub uid: Option<String>,
}

/// Why a read pinned to a context's identity ([`ReadPin`]) was not answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinnedReadError {
    /// The context is gone, or is no longer the definition or server the pin was taken from.
    /// Nothing was sent, and nothing will be on this pin.
    Changed,
    /// The context is paused until its kubeconfig is confirmed. Nothing was sent.
    Paused,
    /// Anything else (not connected, the core stopped), worded for showing.
    Failed(String),
}

impl PinnedReadError {
    fn stopped() -> Self {
        PinnedReadError::Failed("the core stopped before answering".to_owned())
    }
}

impl std::fmt::Display for PinnedReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PinnedReadError::Changed => f.write_str("the context changed since this view opened"),
            PinnedReadError::Paused => {
                f.write_str("the context is paused until its kubeconfig is confirmed")
            }
            PinnedReadError::Failed(why) => f.write_str(why),
        }
    }
}

/// Why a pinned activation did not happen. The active cluster is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationRefused {
    /// The context is no longer in kubeconfig.
    Removed,
    /// The context now has another slot, definition or server.
    Changed,
    /// The context is paused until its kubeconfig is confirmed.
    Paused,
    /// The cluster was disconnected, and only choosing it again lifts that.
    Disconnected,
    /// The core stopped without answering.
    Stopped,
}

/// What the core's answer to a reload means: `None` when it stopped without answering.
fn reload_outcome(applied: Option<bool>) -> Result<(), ReloadError> {
    match applied {
        Some(true) => Ok(()),
        Some(false) => Err(ReloadError::Failed),
        None => Err(ReloadError::Stopped),
    }
}

#[cfg(test)]
#[test]
fn a_reload_that_was_not_applied_is_an_error() {
    assert_eq!(reload_outcome(Some(true)), Ok(()));
    assert_eq!(reload_outcome(Some(false)), Err(ReloadError::Failed));
    assert_eq!(reload_outcome(None), Err(ReloadError::Stopped));
}

/// Why [`CoreHandle::reload_kubeconfig`] did not apply a reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReloadError {
    #[error("the core stopped before it reloaded kubeconfig")]
    Stopped,
    #[error("the kubeconfig files could not be loaded")]
    Failed,
}

/// What a proxy change saved from Settings set going ([`CoreHandle::apply_proxy`]).
#[derive(Debug)]
pub struct ProxyApplied {
    /// The clusters connected again on the new setting: the selected one, the running set's
    /// members and the clusters watched in the background. Each has a new slot.
    pub reconnecting: Vec<ClusterId>,
    /// The clusters the new setting reaches another way (another proxy, or none). What was pinned
    /// to the old route no longer holds for them: their log streams and shells end, and trust,
    /// unlocks and keep watching given on it must be given again. Known once the
    /// files were read under the new setting (`loaded`); [`ProxyReconnectReport::rerouted`]
    /// always has them.
    pub rerouted: Vec<ClusterId>,
    /// How many port-forwards wait to reconnect on the new setting. Each keeps its local port
    /// and is bound to the new connection once its cluster is back, if it is the same cluster
    /// and the gate still lets it run; otherwise it ends, saying why
    /// ([`ProxyReconnectReport::forwards`]).
    pub forwards: usize,
    /// Whether the kubeconfig files were read under the new setting already. Until they are,
    /// every cluster is held: nothing new connects and nothing is written.
    pub loaded: bool,
    /// Resolves once each cluster in `reconnecting` connected or failed, or after
    /// [`PROXY_REPORT_AFTER`] with what is still connecting counted as failed.
    pub settled: oneshot::Receiver<ProxyReconnectReport>,
}

/// How long a proxy change waits for its reconnections before it reports.
pub const PROXY_REPORT_AFTER: Duration = Duration::from_secs(60);

/// How the clusters a proxy change connected again came back ([`ProxyApplied::settled`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyReconnectReport {
    /// The clusters the new setting reaches another way, as when the report was made.
    pub rerouted: Vec<ClusterId>,
    pub reconnected: Vec<ClusterId>,
    /// Each with why, in words safe to show: never a proxy's credentials.
    pub failed: Vec<(ClusterId, String)>,
    /// How each port-forward running at the change came back.
    pub forwards: Vec<ForwardReconnect>,
}

/// How one port-forward came back from a proxy change ([`ProxyReconnectReport::forwards`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardReconnect {
    pub cluster: ClusterId,
    /// What it forwards: `pod/web port 8080 in demo`.
    pub target: String,
    /// The local port it listens on, unchanged by the change; `None` if it never listened.
    pub local_port: Option<u16>,
    /// Why it ended, in words safe to show; `None` when it reconnected on the same port.
    pub ended: Option<String>,
}

/// The full cluster list. Sent whole whenever kubeconfig is (re)loaded.
#[derive(Debug, Clone, Default)]
pub struct ClustersSnapshot {
    pub shadowed: Vec<crate::kubeconfig::ShadowedEntry>,
    pub clusters: Vec<ClusterSummary>,
    /// Kubeconfig files that could not be read or parsed. The error text may quote the file;
    /// show it through [`crate::redact::safe_error_summary`].
    pub errors: Vec<(PathBuf, String)>,
    /// The files in configured folders that are no kubeconfig. They hold nothing back.
    pub skipped: Vec<PathBuf>,
    /// Every kubeconfig path configured, and whether it existed when it was loaded. A file in a
    /// configured folder is named only if it is a link without its target.
    pub paths: Vec<(PathBuf, bool)>,
}

/// Notifications from the core. Snapshots are shared and read-only.
#[derive(Debug, Clone)]
pub enum Event {
    ClustersChanged(Arc<ClustersSnapshot>),
    /// A recording started by itself on a cluster in trouble, or one waits for a sign-in
    /// (ADR-0018): announced once, through the alert center.
    RecordingStarted(Arc<AutoRecording>),
    /// Each cluster's keep-watching toggle, when any of them changed.
    KeepWatchingChanged(
        Arc<std::collections::BTreeMap<ClusterId, crate::keep_watching::KeepWatchView>>,
    ),
    /// The sign-in queue, when it changed ([`CoreHandle::start_sign_ins`]). `None` once it was
    /// stopped or dismissed.
    SignInQueueChanged(Option<Arc<crate::keep_watching::SignInQueueView>>),
    ActiveChanged(Option<ClusterId>),
    /// The active cluster left the kubeconfig files, so nothing is active any more.
    ActiveRemoved(ClusterId),
    /// Some cluster's state changed ([`CoreHandle::cluster_status`]).
    ClusterStatusChanged,
    ConnectionChanged {
        cluster: ClusterId,
        state: ConnectionState,
    },
    /// Nothing reviewed or confirmed on `cluster` before now may be written: its
    /// [`ClusterSummary::write_epoch`] moved to `write_epoch`.
    WritesEnded {
        cluster: ClusterId,
        write_epoch: u64,
    },
    /// The selected cluster's connection attempts, while it is not connected. `None` once there
    /// is nothing to show.
    ConnectionProgress(Option<ConnectionProgress>),
    /// Clusters whose sign-in that may prompt waits, each with what it waits for: one such
    /// sign-in runs at a time. Sent whole whenever it changes.
    SignInWaits(Arc<std::collections::BTreeMap<ClusterId, SignInWait>>),
    /// Settings were loaded, reloaded, or written. When `settings.toml` cannot be read, `error`
    /// says why and `settings` are what applies meanwhile (nothing trusted).
    SettingsChanged {
        settings: Arc<Settings>,
        error: Option<String>,
        /// The file reads again, and only a restart applies it: `error` then says so, and nothing
        /// in the file needs fixing.
        restart_needed: bool,
        /// The newest Trust or Stop Trusting request whose write has finished: settings events
        /// can be merged, so a front end tells by this that one it asked for is done.
        trust_settled: u64,
    },
    /// Discovery ran for a cluster: at connect, and again when its CRDs change. On failure,
    /// `error` is set and `discovery` holds the previous result, if any.
    DiscoveryChanged {
        cluster: ClusterId,
        /// The generation of the slot it was discovered for ([`ClusterSummary::generation`]):
        /// one for an older slot is stale.
        generation: u64,
        discovery: Option<Arc<ClusterDiscovery>>,
        error: Option<String>,
    },
    /// A problem worth showing that is not tied to one cluster's connection.
    Error(String),
}

/// What is told of a recording ([`AutoRecording`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordingNews {
    /// Automatic recording started it.
    Started,
    /// It pauses until its cluster is signed in to. Told once for each pause.
    SignInNeeded,
}

/// What happened by itself to a recording ([`Event::RecordingStarted`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRecording {
    pub cluster: ClusterId,
    pub namespace: String,
    pub target: crate::recordings::RecordingTarget,
    pub id: crate::recordings::RecordingId,
    pub news: RecordingNews,
}

/// What [`CoreHandle::store_for_tests`] returns: keep it while the test reads the stores.
#[cfg(any(test, feature = "test-support"))]
pub struct StoredForTests(
    #[expect(dead_code, reason = "held, not read")] watch::Receiver<Arc<KindSnapshot>>,
);

/// How long [`CoreHandle::stored_snapshots`] waits for the watches nobody subscribes to, to
/// build their snapshots: a few of their 100 ms publish intervals.
pub const STORED_WAIT: Duration = Duration::from_millis(300);

/// Core work is mostly waiting on the network; blocking work (file reads, exec plugins) runs on
/// tokio's separate blocking pool.
const CORE_WORKER_THREADS: usize = 4;
/// The most a quit waits for the action log's disk: well inside the app's whole 200 ms.
const ACTION_LOG_QUIT_WAIT: Duration = Duration::from_millis(100);

/// The front end's handle to the core. Cheap to clone; the runtime stops when the last clone is
/// dropped.
#[derive(Clone)]
pub struct CoreHandle {
    commands: crate::core_queue::CoreQueue<Command>,
    requests: crate::core_queue::CoreQueue<Request>,
    events: crate::events::EventSource,
    hubs: HubRegistry,
    next_subscription: Arc<AtomicU64>,
    unlocks: SessionUnlocks,
    holds: crate::recheck::DefinitionHolds,
    log_budget: Arc<crate::logs::LogBudget>,
    telemetry: crate::telemetry::TelemetryBoard,
    statuses: crate::cluster_status::ClusterStore,
    kept: crate::manager::KeptGrants,
    disconnects: crate::manager::DisconnectCount,
    forwards: crate::manager::ForwardSignals,
    access: Arc<crate::access::AccessCache>,
    action_log: crate::action_log::ActionLog,
    /// Set by [`Self::bound_to`]: one-off reads go only to this member.
    bound: Option<Arc<AdmittedMember>>,
    runtime: tokio::runtime::Handle,
    /// Where `settings.toml` is: [`Self::revoke_background_sign_in_now`] writes it directly.
    config_dir: Arc<std::path::Path>,
    _runtime: Arc<RuntimeGuard>,
}

impl CoreHandle {
    /// The cached access checks ([`crate::access`]).
    pub(crate) fn access_cache(&self) -> Arc<crate::access::AccessCache> {
        self.access.clone()
    }

    /// Starts the tokio runtime on background threads and the cluster manager on it.
    pub fn start(config: CoreConfig) -> io::Result<Self> {
        let (handle, manager) = Self::unstarted(config)?;
        handle.runtime.spawn(manager);
        Ok(handle)
    }

    /// The handle with its runtime started, and the cluster manager's run, not spawned yet:
    /// until it is, commands and requests wait in their queues.
    fn unstarted(
        config: CoreConfig,
    ) -> io::Result<(Self, impl Future<Output = ()> + Send + 'static)> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(CORE_WORKER_THREADS)
            .thread_name("flint-core")
            .enable_all()
            .build()?;
        let (cmd_tx, cmd_rx) = crate::core_queue::CoreQueue::new();
        let (req_tx, req_rx) = crate::core_queue::CoreQueue::new();
        let (event_tx, event_rx) = crate::events::queue();
        let hubs = HubRegistry::default();
        let unlocks = SessionUnlocks::default();
        let config_dir: Arc<std::path::Path> = Arc::from(config.config_dir.as_path());
        let manager = ClusterManager::new(config, event_tx, hubs.clone(), unlocks.clone());
        let log_budget = manager.log_budget();
        let telemetry = manager.telemetry_board();
        let statuses = manager.cluster_store();
        let holds = manager.definition_holds();
        let kept = manager.kept_grants();
        let disconnects = manager.disconnect_count();
        let forwards = manager.forward_signals();
        let recordings = manager.recordings_shared();
        let handle = Self {
            commands: cmd_tx,
            requests: req_tx,
            events: event_rx,
            hubs,
            next_subscription: Arc::new(AtomicU64::new(1)),
            unlocks,
            holds,
            log_budget,
            telemetry,
            statuses,
            kept,
            disconnects,
            forwards,
            access: Arc::default(),
            action_log: crate::action_log::ActionLog::new(&config_dir),
            bound: None,
            runtime: runtime.handle().clone(),
            config_dir,
            _runtime: Arc::new(RuntimeGuard(Some(runtime), recordings)),
        };
        Ok((handle, manager.run(cmd_rx, req_rx)))
    }

    /// Where a write, a fleet run and a followed rollout log what they did.
    pub(crate) fn action_log(&self) -> &crate::action_log::ActionLog {
        &self.action_log
    }

    /// What Flint changed from this computer ([`crate::action_log`]), everything that ended
    /// before this call included. Asks no cluster anything. Works on any executor.
    pub fn read_action_log(
        &self,
    ) -> impl Future<Output = Result<crate::action_log::ActionLogRead, String>> + Send + 'static
    {
        self.action_log.read()
    }

    /// For a quit: at once, logs each write under way as having an unknown outcome, without
    /// touching the write. The future resolves once the log is on disk, within
    /// 100 ms in any case. Works on any executor.
    pub fn quit_action_log(&self) -> impl Future<Output = ()> + Send + use<> {
        let written = self.action_log.quit();
        let wait = self
            .runtime
            .spawn(async move { tokio::time::timeout(ACTION_LOG_QUIT_WAIT, written).await });
        async move {
            let _ = wait.await;
        }
    }

    /// Whether saving to `path` would replace the action log itself.
    pub fn is_action_log_file(&self, path: &std::path::Path) -> bool {
        self.action_log.is_own_file(path)
    }

    /// Moves each time this Flint adds to the action log.
    pub fn action_log_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.action_log.changes()
    }

    pub fn problem_suppressions(&self) -> Vec<crate::suppressions::Suppression> {
        self.telemetry.suppressions.active(jiff::Timestamp::now())
    }

    /// Blocks on the config lock. Running feeds wake after the atomic write.
    pub fn suppress_problem(
        &self,
        rule: crate::suppressions::Suppression,
    ) -> Result<(), crate::settings::SettingsError> {
        self.telemetry
            .suppressions
            .add(&self.config_dir, rule, jiff::Timestamp::now())
    }

    /// Ends the suppression [`Suppression::id`](crate::suppressions::Suppression::id) names before
    /// it expires. `false` if it is not in force any more. Blocks on the config lock. Running
    /// feeds wake after the atomic write, and count its problems again.
    pub fn end_suppression(&self, id: &str) -> Result<bool, crate::settings::SettingsError> {
        self.telemetry.suppressions.remove(&self.config_dir, id)
    }

    /// [`Command::RevokeBackgroundSignIn`], and the consent saved for `cluster` (#1016) removed
    /// from `settings.toml` before this returns, whatever its route: for a quit, which does not
    /// wait for the manager's queue to write the removal (#1099). Removing it is the safe
    /// direction: at worst the next launch asks again. Blocks on the settings lock, for up to
    /// the save lock's wait.
    pub fn revoke_background_sign_in_now(&self, cluster: &str) -> Result<(), String> {
        self.send(Command::RevokeBackgroundSignIn(cluster.to_owned()));
        crate::settings::forget_watched_sign_in(&self.config_dir, cluster)
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Each member of the running set and its state, in kubeconfig order. Empty if the core
    /// stopped.
    pub fn running_set(&self) -> impl Future<Output = Vec<MemberReport>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::RunningSet { reply });
        async move { rx.await.unwrap_or_default() }
    }

    /// The connection of each context a write could be asked for on now, as the core holds it.
    /// Empty if the core stopped: then no connection is the one anything was reviewed on.
    pub fn connection_identities(
        &self,
    ) -> impl Future<Output = std::collections::BTreeMap<ClusterId, ConnectionIdentity>> + Send + 'static
    {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::ConnectionIdentities { reply });
        async move { rx.await.unwrap_or_default() }
    }

    /// The connection of `cluster` a write could be asked for on now, as
    /// [`Self::connection_identities`] gives it, built for that context alone. `None` if it has
    /// none, or the core stopped.
    pub fn connection_identity_of(
        &self,
        cluster: &str,
    ) -> impl Future<Output = Option<ConnectionIdentity>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::ConnectionIdentityOf {
            cluster: cluster.into(),
            reply,
        });
        async move { rx.await.ok().flatten() }
    }

    /// Each cluster's keep-watching toggle. Empty if the core stopped.
    pub fn keep_watching(
        &self,
    ) -> impl Future<
        Output = std::collections::BTreeMap<ClusterId, crate::keep_watching::KeepWatchView>,
    > + Send
    + 'static {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::KeepWatching { reply });
        async move { rx.await.unwrap_or_default() }
    }

    /// The first step of turning on `cluster`'s background sign-in toggle, for the definition the
    /// toggle showed ([`KeepWatchView::shown_sign_in`](crate::keep_watching::KeepWatchView)). A
    /// newer offer replaces an older one. `Err` says why it can't be turned on. Its approval is for
    /// the saved choice, and is refused if the grant is ended from now on: an Off after the click
    /// wins over a late answer.
    pub fn offer_keep_watching(
        &self,
        cluster: &str,
        shown: u64,
    ) -> impl Future<Output = Result<crate::keep_watching::PluginOffer, String>> + Send + use<>
    {
        self.offer_keep_watching_for(
            cluster,
            shown,
            crate::keep_watching::ApprovalOrigin::Saved,
            None,
        )
    }

    /// [`Self::offer_keep_watching`], approving `origin`: the saved choice or the session's.
    /// `saved` is whether the view clicked showed the choice saved on
    /// ([`KeepWatchView::saved`](crate::keep_watching::KeepWatchView::saved)): an approval for the
    /// saved choice is refused, writing nothing, once the saved choice is no longer that.
    pub fn offer_keep_watching_for(
        &self,
        cluster: &str,
        shown: u64,
        origin: crate::keep_watching::ApprovalOrigin,
        saved: Option<bool>,
    ) -> impl Future<Output = Result<crate::keep_watching::PluginOffer, String>> + Send + use<>
    {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::OfferKeepWatching {
            cluster: cluster.to_owned(),
            shown,
            origin,
            revocations: self.kept.revocations(cluster),
            saved,
            reply,
        });
        async move {
            rx.await
                .unwrap_or_else(|_| Err("Flint is shutting down.".to_owned()))
        }
    }

    /// [`Self::offer_keep_watching`], for the background sign-in switch of a Settings row, which
    /// shows before the cluster is kept watched. The offer, approved, goes in the
    /// [`KeepWatchingOn::sign_in`](crate::keep_watching::KeepWatchingOn::sign_in) of the Save
    /// that turns keep watching on, and the core gives the consent only if that Save writes the
    /// entry. A newer offer for the cluster replaces an older one.
    pub fn offer_settings_sign_in(
        &self,
        cluster: &str,
        shown: u64,
    ) -> impl Future<Output = Result<crate::keep_watching::PluginOffer, String>> + Send + use<>
    {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::OfferSettingsSignIn {
            cluster: cluster.to_owned(),
            shown,
            reply,
        });
        async move {
            rx.await
                .unwrap_or_else(|_| Err("Flint is shutting down.".to_owned()))
        }
    }

    /// Ends every keep-watching grant for the quit under way, before this returns and without
    /// the manager's queue. Resolves once their plugins are killed, after a short bounded wait
    /// at most, or at once if the core stopped.
    pub fn stop_keep_watching(&self) -> impl Future<Output = ()> + Send + use<> {
        self.forwards.quit();
        let wait = self.runtime.spawn(self.kept.quit());
        async move {
            let _ = wait.await;
        }
    }

    /// What the feed of `cluster` knows. `None` while it has none: it is neither kept watching,
    /// selected nor in the running set, is not connected, is paused, or its sign-in runs a program and it is in the background without
    /// consent. A kept cluster that stopped or can't be reached shows its last values, with
    /// their age in the status. Never blocks.
    pub fn telemetry(&self, cluster: &str) -> Option<crate::telemetry::ClusterTelemetry> {
        self.telemetry.get(cluster)
    }

    /// [`Self::telemetry`] of `member`, only from a feed that started on the endpoint it was
    /// admitted on. Starts nothing and never blocks.
    pub fn member_telemetry(
        &self,
        member: &AdmittedMember,
    ) -> Option<crate::telemetry::ClusterTelemetry> {
        self.telemetry.get_on(member.context(), &member.at)
    }

    /// [`Self::telemetry`] for a Helm view, only from a feed on the endpoint the view's `pin`
    /// reads, so a context pointed elsewhere says nothing of the releases listed before.
    pub fn helm_telemetry(
        &self,
        cluster: &str,
        pin: &HelmPin,
    ) -> Option<crate::telemetry::ClusterTelemetry> {
        self.telemetry.get_on(cluster, &pin.pin)
    }

    /// [`Self::telemetry`] of every cluster with a running feed, by cluster name.
    pub fn all_telemetry(&self) -> Vec<crate::telemetry::ClusterTelemetry> {
        self.telemetry.all()
    }

    /// `cluster`'s state and latest values: what the sidebar, the home screen and the cluster's
    /// own screens show, under one name. `None` for a cluster the core has no slot for. Never
    /// blocks.
    pub fn cluster_status(&self, cluster: &str) -> Option<crate::cluster_status::ClusterStatus> {
        let (generation, presence) = self.cluster_presence(cluster)?;
        let telemetry = self
            .telemetry
            .get(cluster)
            .filter(|telemetry| telemetry.generation == generation);
        Some(crate::cluster_status::ClusterStatus {
            generation,
            presence,
            telemetry,
        })
    }

    /// [`Self::cluster_status`]'s state alone, with the slot generation it describes: cheap
    /// enough for every row of every frame, since it reads no values.
    pub fn cluster_presence(
        &self,
        cluster: &str,
    ) -> Option<(u64, crate::cluster_status::Presence)> {
        let written = self.statuses.get(cluster)?;
        let states = if written.selected {
            self.hubs.states(cluster)
        } else {
            Vec::new()
        };
        let presence =
            crate::cluster_status::with_watches(written.presence, written.selected, &states);
        Some((written.generation, presence))
    }

    /// Wakes when any cluster's telemetry changes, or a feed starts or stops.
    pub fn telemetry_updates(&self) -> crate::telemetry::TelemetryUpdates {
        self.telemetry.updates()
    }

    /// Wakes when the telemetry of one of `clusters` changes, or a feed of theirs starts or
    /// stops, and for no other cluster: what a view of these clusters follows.
    pub fn telemetry_updates_of<'a>(
        &self,
        clusters: impl IntoIterator<Item = &'a str>,
    ) -> crate::telemetry::TelemetryUpdates {
        self.telemetry.updates_of(clusters)
    }

    /// Has `cluster`'s feed poll `need` while the result lives: Warning events and claims, or pod
    /// usage, which a feed reads only while someone does. A feed that starts later polls it too.
    /// Starts no feed and connects nothing. Never blocks.
    pub fn want_side_reads(
        &self,
        cluster: &str,
        need: crate::telemetry::SideNeed,
    ) -> crate::telemetry::SideInterest {
        self.telemetry.want_side_reads(cluster, need)
    }

    /// Opens a live list of `kind` on `cluster`. While the subscription lives, the kind is
    /// watched whenever the cluster is active, in both watch modes. The first
    /// [`Subscription::changed`] resolves at once, or, for a kind watched with nobody reading it,
    /// once the watch has published its current rows; later ones at most about every 100 ms,
    /// however fast the cluster changes. Dropping the subscription closes it. Never blocks.
    pub fn subscribe(&self, cluster: &str, kind: &KindId) -> Subscription {
        let id = self.next_subscription.fetch_add(1, Ordering::Relaxed);
        let (rx, request) = match self.bound.as_deref() {
            // Bound to a member: its own channel, which the core connects only while the member
            // holds, so it can't read what a watch of a replacement server publishes.
            Some(member) => {
                let empty = KindSnapshot::empty(cluster.to_owned(), kind.clone(), SyncState::Idle);
                let (feed, mut rx) = watch::channel(Arc::new(empty));
                rx.mark_changed();
                let request = Request::SubscribeMember {
                    id,
                    cluster: cluster.to_owned(),
                    member: member.clone(),
                    kind: kind.clone(),
                    feed,
                };
                (rx, request)
            }
            None => {
                // Marked unseen unless the hub let its rows go while nobody read them: then the
                // first `changed` waits for the rows the watch publishes when woken.
                let (hub, rx) = self.hubs.subscribe_current(cluster, kind);
                // A running watch publishes what it held back while nobody listened.
                hub.wake.notify_one();
                let request = Request::Subscribe {
                    id,
                    cluster: cluster.to_owned(),
                    kind: kind.clone(),
                };
                (rx, request)
            }
        };
        let _ = self.requests.push(request);
        Subscription {
            id,
            cluster: cluster.to_owned(),
            kind: kind.clone(),
            rx: Some(rx),
            requests: self.requests.clone(),
        }
    }

    /// Views share the slot's requests watch. Dropping the last receiver starts its idle timer.
    pub(crate) async fn open_namespace_requests(
        &self,
        cluster: &str,
    ) -> Option<watch::Receiver<Arc<crate::namespace_summary::NamespaceRequests>>> {
        if !matches!(self.read_binding(cluster), Ok(None)) {
            return None;
        }
        let (reply, received) = oneshot::channel();
        self.requests
            .push(Request::OpenNamespaceRequests {
                cluster: cluster.to_owned(),
                reply,
            })
            .ok()?;
        received.await.ok().flatten()
    }

    /// Views share the slot's namespace-limited problems watch.
    pub(crate) async fn open_namespace_problems(
        &self,
        cluster: &str,
    ) -> Option<watch::Receiver<Arc<crate::namespace_summary::NamespaceProblemCounts>>> {
        if !matches!(self.read_binding(cluster), Ok(None)) {
            return None;
        }
        let (reply, received) = oneshot::channel();
        self.requests
            .push(Request::OpenNamespaceProblems {
                cluster: cluster.to_owned(),
                reply,
            })
            .ok()?;
        received.await.ok().flatten()
    }

    /// Marks the overview of the slot `generation` of `cluster` as showing until the result is
    /// dropped. The cluster's feed runs whether or not one is showing, in either watch mode
    /// (#715). Once the core accepts the generation, and until the slot is replaced, the feed
    /// also polls the cluster's Warning events and claims on the connection it already has. Reads
    /// only. A handle bound to a member starts nothing. Never blocks. The core compares the generation as it registers, so a context re-pointed
    /// meanwhile registers nothing, and [`OverviewInterest::telemetry`] never reads the feed of a later slot.
    pub fn open_overview_on(&self, cluster: &str, generation: u64) -> OverviewInterest {
        let id = self.next_subscription.fetch_add(1, Ordering::Relaxed);
        let (live, seen) = watch::channel(false);
        if matches!(self.read_binding(cluster), Ok(None)) {
            let _ = self.requests.push(Request::OpenOverviewOn {
                id,
                cluster: cluster.to_owned(),
                generation,
                live,
            });
        }
        OverviewInterest {
            id,
            requests: self.requests.clone(),
            bound: Some(BoundOverview {
                cluster: cluster.to_owned(),
                board: self.telemetry.clone(),
                live: seen,
            }),
        }
    }

    /// Classifies every pin and runs those that can join, in one step of the core. Too few
    /// leaves the running set as it was. Taken in the order sent, whether or not awaited.
    pub fn open_running_set(
        &self,
        pins: Vec<ClusterPin>,
    ) -> impl Future<Output = Result<OpenedSet, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::OpenRunningSet { pins, reply });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// Bind dashboard reads to the saved endpoints without joining any cluster.
    pub fn dashboard_members(
        &self,
        set: crate::cluster_sets::ClusterSet,
    ) -> impl Future<Output = Option<OpenedSet>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::DashboardMembers { set, reply });
        async move { rx.await.ok() }
    }

    /// What [`Self::open_running_set`] would do with `pins` if sent now, changing nothing: the
    /// members it would admit, under the same checks. Too few admits none and leaves the running
    /// set as it is. Taken in the order sent, so it sees every change sent before it.
    pub fn preview_running_set(
        &self,
        pins: Vec<ClusterPin>,
    ) -> impl Future<Output = Result<OpenedSet, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::PreviewRunningSet {
            pins,
            drawn: None,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// [`Self::preview_running_set`] for pins each drawn on a connection
    /// ([`ClusterSummary::connection_identity`] as the caller showed it): a context also stays
    /// out, as [`LeftOutReason::Changed`], unless the core has it on exactly that connection now.
    /// What a view that drew its clusters asks, so the core never admits a definition, endpoint,
    /// slot or write epoch the view did not show, even before the view has caught up.
    pub fn preview_running_set_drawn(
        &self,
        drawn: Vec<(ClusterPin, Option<ConnectionIdentity>)>,
    ) -> impl Future<Output = Result<OpenedSet, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let (pins, drawn) = drawn.into_iter().unzip();
        let sent = self.requests.push(Request::PreviewRunningSet {
            pins,
            drawn: Some(drawn),
            reply,
        });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// [`Self::preview_running_set_drawn`] for the one cluster left of a fleet action whose others
    /// were left out: too few for a set, and admitted under the same checks.
    pub fn preview_drawn_member(
        &self,
        pin: ClusterPin,
        drawn: ConnectionIdentity,
    ) -> impl Future<Output = Result<OpenedSet, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self
            .requests
            .push(Request::PreviewDrawnMember { pin, drawn, reply });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// Makes the running set exactly `pins`; none clears it. Every pin is checked against the
    /// context's confirmed server first: if any fails, no member joins or leaves and the error
    /// says which. Taken in the order sent, whether or not the future is awaited.
    pub fn admit_running_set(
        &self,
        pins: Vec<ClusterPin>,
    ) -> impl Future<Output = Result<Vec<AdmittedMember>, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::AdmitRunningSet { pins, reply });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// For "Watch Set" on an open cluster set (#1067): saves Keep Watching on for each of
    /// `members`, as the set admitted it. Each must still be on the exact definition (its whole
    /// context, cluster and user entries) and route (server and proxy) it was admitted on, and
    /// not turned off or disconnected since this call; any other is refused, with why. The rest
    /// are checked as a Settings save is, the cap counting every saved entry and the session's
    /// choices, and written in one settings write, or none of them is. It gives no background
    /// sign-in consent: a member whose sign-in runs a command waits for its own toggle.
    pub fn watch_set(
        &self,
        members: &[AdmittedMember],
    ) -> impl Future<Output = crate::keep_watching::SetWatchOutcome> + Send + 'static {
        let revoked = members
            .iter()
            .map(|member| {
                let id = member.context().to_owned();
                let count = self.kept.revocations(&id);
                (id, count)
            })
            .collect();
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::WatchSet {
            members: members.to_vec(),
            revoked,
            reply,
        });
        async move {
            let not_sent = |why: &str| crate::keep_watching::SetWatchOutcome {
                not_written: Some(why.to_owned()),
                ..Default::default()
            };
            if sent.is_err() {
                return not_sent("the core is not running");
            }
            rx.await
                .unwrap_or_else(|_| not_sent("the core stopped before answering"))
        }
    }

    /// Connects a member of the running set again now, if its connection failed, rather than when
    /// its backoff ends. It does no more than the backoff's own retry: the member stays in the
    /// set, nothing is selected, and only one that says [`FailedNext::Retry`] is tried. Any other
    /// is refused, and so is one that changed or is no longer on `definition`
    /// ([`KeepWatchView::definition`](crate::keep_watching::KeepWatchView)), as the button was
    /// drawn with. Resolves once the attempt is asked for; its result arrives as the member's
    /// status.
    ///
    /// Like the backoff, it goes by the kubeconfig as last read: in the moment between an edit of
    /// the file and its reload it can contact the server the file named before.
    pub fn retry_member(
        &self,
        member: &AdmittedMember,
        definition: Option<u64>,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::RetryMember {
            member: member.clone(),
            definition,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// For a click on a member's Sign in alone: runs its sign-in once, now, if it waits for one
    /// and is still exactly the member the set view showed, on `definition`
    /// ([`KeepWatchView::definition`](crate::keep_watching::KeepWatchView)) and, for an exec
    /// plugin, on the plugin definition `shown`
    /// ([`KeepWatchView::shown_sign_in`](crate::keep_watching::KeepWatchView)). The click is the
    /// consent for that one start of the program: nothing is saved, nothing retries it, and it
    /// turns no background sign-in on. A change since refuses it, and nothing runs. Its program
    /// must start within a minute of `clicked`, asleep or awake, or it runs nothing. Resolves
    /// once the attempt is asked for; its result arrives as the member's status.
    pub fn sign_in_member(
        &self,
        member: &AdmittedMember,
        definition: Option<u64>,
        shown: Option<u64>,
        clicked: SignInClick,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::SignInMember {
            member: member.clone(),
            definition,
            shown,
            clicked,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// For a click on the Sign in of a cluster's fleet home card alone: runs the sign-in of
    /// `cluster`, kept watching, once, now, if it waits for one and is still at `server` on
    /// `definition` ([`KeepWatchView::definition`](crate::keep_watching::KeepWatchView)) and the
    /// plugin definition `shown`
    /// ([`KeepWatchView::shown_sign_in`](crate::keep_watching::KeepWatchView)), as the card was
    /// drawn. The same rules as [`Self::sign_in_member`]: the click is the consent for that one
    /// start of the program, with no input; nothing is saved, nothing retries it, and it turns no
    /// background sign-in on. A change since refuses it, and nothing runs. Its program must start
    /// within a minute of `clicked`, asleep or awake, or it runs nothing. Resolves once the
    /// connection is started; its result arrives as the cluster's keep-watching state.
    pub fn sign_in_watched(
        &self,
        cluster: &str,
        server: &str,
        definition: Option<u64>,
        shown: Option<u64>,
        clicked: SignInClick,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::SignInWatched {
            cluster: cluster.to_owned(),
            server: server.to_owned(),
            definition,
            shown,
            // A stop or disconnect sent after this ends grants at once, outside the queues:
            // the click is refused if one came first.
            revoked: self.kept.revocations(cluster),
            clicked,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// For a click on Home's Sign in for several watched clusters alone: signs `targets` in one
    /// after another, each by the rules of [`Self::sign_in_watched`]. The click is the consent for
    /// one run for each target whose
    /// [`SharedCredential::execution`](crate::keep_watching::SharedCredential) is the first
    /// one's, so what it was drawn with must name those clusters. The queue stops before any
    /// other run and asks for it ([`SignInQueueView::asks`](crate::keep_watching::SignInQueueView),
    /// [`Self::allow_sign_ins`]); so it does for one whose turn came more than a minute after its
    /// click. A change of any target's definition, server or program ends the queue. Nothing
    /// runs if a target changed before the click arrived, or while another queue goes on.
    pub fn start_sign_ins(
        &self,
        targets: Vec<crate::keep_watching::SignInTarget>,
        clicked: SignInClick,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        // As in `sign_in_watched`: a stop or disconnect since refuses that cluster's run.
        let targets = targets
            .into_iter()
            .map(|target| {
                let revoked = self.kept.revocations(&target.cluster);
                (target, revoked)
            })
            .collect();
        self.ask_sign_ins(move |reply| Request::StartSignIns {
            targets,
            clicked,
            reply,
        })
    }

    /// For a click on what sign-in queue `queue` asks alone: the consent for one run for each of
    /// `targets`, as [`SignInAsk`](crate::keep_watching::SignInAsk) showed them. Refused, and
    /// nothing runs, if the queue asks for anything else by now.
    pub fn allow_sign_ins(
        &self,
        queue: u64,
        targets: Vec<crate::keep_watching::SignInTarget>,
        clicked: SignInClick,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        self.ask_sign_ins(move |reply| Request::AllowSignIns {
            queue,
            targets,
            clicked,
            reply,
        })
    }

    fn ask_sign_ins(
        &self,
        request: impl FnOnce(oneshot::Sender<Result<(), String>>) -> Request,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(request(reply));
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// What a fleet run asks before each write where [`Self::connect_fleet`] held nothing for it,
    /// its clusters being connected apart from the fleet action that is under way
    /// ([`FleetPreview::on`](crate::fleet::FleetPreview::on)).
    pub fn connected_apart(&self) -> crate::fleet_connect::FleetHold {
        crate::fleet_connect::FleetHold::apart(self.requests.clone())
    }

    /// Connects each of `targets`' own slot, for a fleet action to review and write on, without
    /// selecting it: the active cluster stays, and no watch starts. Nothing is connected for more
    /// clusters than one run takes
    /// ([`MAX_OPEN_TOGETHER_MEMBERS`](crate::cluster_sets::MAX_OPEN_TOGETHER_MEMBERS)), nor while
    /// another such connection is held. A cluster is connected only while it is exactly what
    /// `targets` says, not paused or unconfirmed, and kept watching by a feed that is up, unless
    /// its slot is connected already. One whose credential runs a command runs none until its own
    /// click ([`FleetConnection::sign_in`](crate::fleet_connect::FleetConnection::sign_in)).
    /// Dropping the result lets go of every slot connected for it. The refusal says when the
    /// clusters need no connection of this kind, being connected apart from the one held.
    pub fn connect_fleet(
        &self,
        targets: Vec<crate::fleet_connect::FleetConnectTarget>,
    ) -> impl Future<
        Output = Result<
            crate::fleet_connect::FleetConnection,
            crate::fleet_connect::FleetConnectRefusal,
        >,
    > + Send
    + 'static {
        // A disconnect sent since, as in `activate_pinned`, refuses that cluster.
        let targets = targets
            .into_iter()
            .map(|target| {
                let asked = self.disconnects.of(&target.cluster);
                (target, asked)
            })
            .collect();
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::ConnectFleet { targets, reply });
        let (requests, kept) = (self.requests.clone(), self.kept.clone());
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned().into());
            }
            let opened = rx
                .await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned().into()))?;
            Ok(crate::fleet_connect::FleetConnection::new(
                opened, requests, kept,
            ))
        }
    }

    /// Why `member` no longer stands for its context, or `None`. A stopped core counts as changed.
    pub fn check_member(
        &self,
        member: &AdmittedMember,
    ) -> impl Future<Output = Option<String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::CheckMember {
            member: member.clone(),
            reply,
        });
        async move {
            if sent.is_err() {
                return Some("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Some("the core stopped before answering".to_owned()))
        }
    }

    /// This handle with what it starts bound to `member`: one-off reads, subscriptions, sessions
    /// and reviewed writes are refused if the context is no longer the definition admitted.
    pub fn bound_to(&self, member: AdmittedMember) -> Self {
        Self {
            bound: Some(Arc::new(member)),
            ..self.clone()
        }
    }

    /// How many times `cluster` was asked to disconnect, for a write to stamp when it starts.
    pub(crate) fn disconnects_of(&self, cluster: &str) -> u64 {
        self.disconnects.of(cluster)
    }

    /// Whether a write stamped with `asked` must stop ([`Self::disconnects_of`]).
    pub(crate) fn disconnect_ends_write(&self, cluster: &str, asked: u64) -> bool {
        self.disconnects.ends_write(cluster, asked)
    }

    /// Counts a disconnect of `cluster` as asked for, without sending it to the core.
    #[cfg(test)]
    pub(crate) fn ask_disconnect_for_test(&self, cluster: &str) {
        self.disconnects.bump(cluster);
    }

    pub(crate) fn is_bound(&self) -> bool {
        self.bound.is_some()
    }

    /// Refuses a write whose client, read at `pin`, is not on the definition this handle's
    /// member was admitted on. Asked before the credential is used.
    pub(crate) fn check_admitted(&self, cluster: &str, pin: &ContextPin) -> Result<(), WriteError> {
        match self.bound.as_deref() {
            Some(member) if !member.holds(cluster, pin) => Err(WriteError::ConnectionChanged),
            _ => Ok(()),
        }
    }

    /// The member a read of `cluster` is bound to; an error if this handle is bound to another.
    fn read_binding(&self, cluster: &str) -> Result<Option<AdmittedMember>, String> {
        match self.bound.as_deref() {
            Some(member) if member.context() != cluster => Err(format!(
                "\"{cluster}\" is not the cluster this view belongs to"
            )),
            bound => Ok(bound.cloned()),
        }
    }

    /// Fetches one object (managedFields removed, rendered as YAML too) and the events about
    /// it, for a detail view. The future works on any executor and fails if the cluster is not
    /// connected or does not serve `kind`.
    pub fn fetch_object(
        &self,
        cluster: &str,
        kind: &KindId,
        namespace: Option<&str>,
        name: &str,
    ) -> impl Future<Output = Result<Arc<ObjectDetail>, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let binding = self.read_binding(cluster);
        let refused = binding.as_ref().err().cloned();
        let sent = match binding {
            Ok(member) => self
                .requests
                .push(Request::FetchObject {
                    cluster: cluster.to_owned(),
                    kind: kind.clone(),
                    namespace: namespace.map(str::to_owned),
                    name: name.to_owned(),
                    member,
                    reply,
                })
                .map_err(drop),
            Err(_) => Err(()),
        };
        async move {
            if let Some(refused) = refused {
                return Err(refused);
            }
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// Reads the events about the object `uid` again, as [`Self::fetch_object`] reads them, for a
    /// detail view that stays open: an event does not change its object. `namespace` is the
    /// object's. The future works on any executor and fails if the cluster is not connected.
    pub fn fetch_object_events(
        &self,
        cluster: &str,
        namespace: Option<&str>,
        uid: &str,
    ) -> impl Future<Output = Result<ObjectEvents, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let binding = self.read_binding(cluster);
        let refused = binding.as_ref().err().cloned();
        let sent = match binding {
            Ok(member) => self
                .requests
                .push(Request::FetchObjectEvents {
                    cluster: cluster.to_owned(),
                    namespace: namespace.map(str::to_owned),
                    uid: uid.to_owned(),
                    member,
                    reply,
                })
                .map_err(drop),
            Err(_) => Err(()),
        };
        async move {
            if let Some(refused) = refused {
                return Err(refused);
            }
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// Fetches the cluster's OpenAPI v3 schemas of `api_version` (`GET`s only), which the YAML
    /// editor checks an edit against as it is typed (UP-50). Advisory: a review still asks the
    /// server. The future works on any executor and fails if the cluster is not connected.
    pub fn fetch_schemas(
        &self,
        cluster: &str,
        api_version: &str,
    ) -> impl Future<Output = Result<Arc<ObjectSchemas>, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let binding = self.read_binding(cluster);
        let refused = binding.as_ref().err().cloned();
        let sent = match binding {
            Ok(member) => self
                .requests
                .push(Request::FetchSchemas {
                    cluster: cluster.to_owned(),
                    api_version: api_version.to_owned(),
                    member,
                    reply,
                })
                .map_err(drop),
            Err(_) => Err(()),
        };
        async move {
            if let Some(refused) = refused {
                return Err(refused);
            }
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// Fetches one object and nothing else (no events), only while `cluster` is not paused and is
    /// still the definition `pin` was taken from. The core checks that as it takes the client, so
    /// a refused read sends no request. Starts no connection. Works on any executor.
    pub fn fetch_pinned_object(
        &self,
        cluster: &str,
        pin: &ReadPin,
        kind: &KindId,
        namespace: Option<&str>,
        name: &str,
    ) -> impl Future<Output = Result<Arc<ObjectDetail>, String>> + Send + 'static {
        self.fetch_compare_object(
            cluster,
            pin,
            crate::compare::CompareTarget {
                kind: kind.clone(),
                namespace: namespace.map(str::to_owned),
                name: name.to_owned(),
            },
            crate::compare::ReadThrough::Slot,
        )
    }

    /// Like [`Self::fetch_pinned_object`], on the connection `through` names. It never connects
    /// the cluster or signs in to it.
    pub fn fetch_compare_object(
        &self,
        cluster: &str,
        pin: &ReadPin,
        target: crate::compare::CompareTarget,
        through: crate::compare::ReadThrough,
    ) -> impl Future<Output = Result<Arc<ObjectDetail>, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::FetchPinnedObject {
            through,
            cluster: cluster.to_owned(),
            pin: pin.clone(),
            kind: target.kind,
            namespace: target.namespace,
            name: target.name,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }

    /// The cluster's current discovery results (navigation and kinds), if discovery has run.
    /// The same value also arrives as [`Event::DiscoveryChanged`]; this serves views that open
    /// later. Works on any executor.
    pub fn discovery(
        &self,
        cluster: &str,
    ) -> impl Future<Output = Option<Arc<ClusterDiscovery>>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::Discovery {
            cluster: cluster.to_owned(),
            reply,
        });
        async move { rx.await.ok().flatten() }
    }

    /// Activates `cluster` if it is still the slot `generation` with identity `pin`. The core
    /// compares them in the step that activates, so a reload cannot repoint the context between
    /// the check and the switch. Asked for after a disconnect the core has run, it connects the
    /// cluster again, as selecting it does; asked for before one, it is refused. Works on any
    /// executor.
    pub fn activate_pinned(
        &self,
        cluster: &str,
        pin: ReadPin,
        generation: u64,
    ) -> impl Future<Output = Result<(), ActivationRefused>> + Send + 'static + use<> {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::ActivatePinned {
            cluster: cluster.to_owned(),
            pin,
            generation,
            asked: self.disconnects.of(cluster),
            reply,
        });
        async move { rx.await.unwrap_or(Err(ActivationRefused::Stopped)) }
    }

    /// Reloads the kubeconfig files now, and resolves once the reload is applied, or with why it
    /// was not: an acknowledgement that does not depend on the event stream or the file watcher.
    /// A file that fails to parse does not fail the reload: it is reported in the cluster list.
    /// Works on any executor.
    pub fn reload_kubeconfig(
        &self,
    ) -> impl Future<Output = Result<(), ReloadError>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::ReloadKubeconfig { reply });
        async move { reload_outcome(rx.await.ok()) }
    }

    /// Writes `writes` to `settings.toml` in one save, all of them or none, and resolves once
    /// they are written and applied, with the settings as saved, or with the (sanitized) reason
    /// they were not. The change also arrives as
    /// `Event::SettingsChanged`, and a failure as `Event::Error`. Like every settings write it
    /// refuses while `settings.toml` is invalid. Works on any executor.
    ///
    /// Keep watching turned off ([`crate::settings::SettingsWrite::KeepWatching`] with `on:
    /// None`) ends that cluster's grant here, before the save is queued, as the overview's toggle
    /// does: whatever runs under it, a Helm run's sign-in included, is ended whether or not the
    /// save is then written.
    pub fn write_settings(
        &self,
        writes: Vec<crate::settings::SettingsWrite>,
    ) -> impl Future<Output = Result<Arc<crate::Settings>, String>> + Send + 'static {
        for write in &writes {
            if let crate::settings::SettingsWrite::KeepWatching { context, on: None } = write {
                self.kept.saved_off(&self.forwards, context);
            }
        }
        // A consent a row's switch gave is refused if its grant is ended from now on.
        let revoked = self.kept.signed_revocations(&writes);
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::WriteSettings {
            writes,
            revoked,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err("the settings could not be sent to be written".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the settings were not written".to_owned()))
        }
    }

    /// Saves `setting` as the `[proxy]` of `settings.toml` and puts it in use without a restart:
    /// every cluster client, feed and background watch is built again on it, and every
    /// port-forward ends. Contexts the new setting reaches another way are on another route, so
    /// sessions and grants pinned to the old one end, as for a re-pointed context. Refused,
    /// changing nothing, for a setting [`crate::settings::ProxySetting::check`] refuses, while
    /// `settings.toml` is invalid, or while it was unreadable when Flint started. Refused too,
    /// writing and reconnecting nothing, when the file's proxy is no longer `expected`, the saved
    /// proxy the change was reviewed over (the error holds
    /// [`crate::settings::PROXY_CHANGED_SINCE_REVIEW`]); the file is then read again, so its
    /// proxy is reported. What it says holds none of the proxy's credentials. Works on any
    /// executor.
    pub fn apply_proxy(
        &self,
        setting: crate::settings::ProxySetting,
        expected: crate::settings::ProxySetting,
    ) -> impl Future<Output = Result<ProxyApplied, String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::ApplyProxy {
            setting,
            expected,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err("the proxy setting could not be sent to be saved".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the proxy setting was not saved".to_owned()))
        }
    }

    /// The kinds of `cluster` being watched (or polled) right now, sorted. For status displays
    /// ("watching 52 kinds") and tests. Works on any executor.
    pub fn watched_kinds(
        &self,
        cluster: &str,
    ) -> impl Future<Output = Vec<(KindId, Feed)>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let _ = self.requests.push(Request::WatchedKinds {
            cluster: cluster.to_owned(),
            reply,
        });
        async move { rx.await.unwrap_or_default() }
    }

    /// The sync state of each kind of `cluster` that is watched, polled or subscribed right now,
    /// sorted by kind, read without subscribing (so it never starts a watch in On view mode).
    /// For status displays such as the navigation's per-kind markers. Takes a short lock and
    /// never waits on core work, so the UI thread may call it.
    pub fn sync_states(&self, cluster: &str) -> Vec<(KindId, SyncState)> {
        self.hubs.states(cluster)
    }

    /// The live object counts of `cluster`'s watch stores, sorted by kind. Takes a short lock
    /// and never subscribes, starts a watch, or waits on core work, so the UI thread may call it.
    pub fn object_counts(&self, cluster: &str) -> Vec<(KindId, ObjectCount)> {
        self.hubs.object_counts(cluster)
    }

    /// The rows the watches of `cluster` hold in memory now, one snapshot per kind that has
    /// listed, for a search over every object (the resource switcher). Never reaches the API
    /// server and never starts a watch, in either watch mode: kinds not watched now are left
    /// out. Answers within about [`STORED_WAIT`]. Works on any executor; dropping the future
    /// stops the work.
    pub fn stored_snapshots(
        &self,
        cluster: &str,
    ) -> impl Future<Output = Vec<Arc<KindSnapshot>>> + Send + 'static {
        let hubs = self.hubs.clone();
        let cluster = cluster.to_owned();
        let task = spawn_aborting(&self.runtime, async move {
            hubs.stored(&cluster, STORED_WAIT).await
        });
        async move { task.await.unwrap_or_default() }
    }

    /// Whether anyone holds an interest in `cluster`'s `need` now, for front-end tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn side_reads_wanted_for_tests(
        &self,
        cluster: &str,
        need: crate::telemetry::SideNeed,
    ) -> bool {
        self.telemetry.side_demand(cluster).borrow().wants(need)
    }

    /// How many follow `cluster`'s telemetry alone, and how many follow every cluster's, for
    /// front-end tests of what wakes a view.
    #[cfg(any(test, feature = "test-support"))]
    pub fn telemetry_followers_for_tests(&self, cluster: &str) -> (usize, usize) {
        self.telemetry.followers(cluster)
    }

    /// How many unattended plugin runs hold a turn in the app's queue, and how many wait for
    /// one, for tests that act while a run waits.
    #[cfg(any(test, feature = "test-support"))]
    pub fn plugin_queue_for_tests(&self) -> (usize, usize) {
        self.kept.runs().queue().counts()
    }

    /// Whether `cluster`'s background sign-in ended at its deadline still waiting for its turn
    /// behind other runs, so its plugin never started (it is tried again), as the app handled
    /// it. A run whose plugin started and ran out of time instead stops the cluster, which then
    /// needs a sign-in.
    #[cfg(any(test, feature = "test-support"))]
    pub fn sign_in_waited_out_for_tests(&self, cluster: &str) -> bool {
        self.kept.waited_out_for_tests(cluster)
    }

    /// Puts `snapshot` in its kind's store as a watch would, for front-end tests of what reads
    /// the stores without subscribing ([`CoreHandle::stored_snapshots`]). While the returned
    /// value is kept, the kind counts as subscribed, so reading it does not wait for a watch
    /// task to build a snapshot (there is none).
    #[cfg(any(test, feature = "test-support"))]
    pub fn store_for_tests(&self, snapshot: KindSnapshot) -> StoredForTests {
        let hub = self.hubs.get_or_create(&snapshot.cluster, &snapshot.kind);
        hub.take_over(snapshot);
        StoredForTests(hub.subscribe())
    }

    /// Runs [`view::compute`] (namespace filter, text filter, sort) on the core's threads, so a
    /// list of 10,000 rows never stalls the UI thread. Resolves to indexes into
    /// `snapshot.rows`. Works on any executor.
    pub fn compute_view(
        &self,
        snapshot: Arc<KindSnapshot>,
        query: ViewQuery,
    ) -> impl Future<Output = Arc<[u32]>> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        self.runtime.spawn_blocking(move || {
            let rows = view::compute(&snapshot, &query, crate::table::unix_now());
            let _ = tx.send(Arc::<[u32]>::from(rows));
        });
        async move { rx.await.unwrap_or_else(|_| Arc::from(Vec::new())) }
    }

    /// Opens a log session: streams the log of `subject` on `cluster` into a ring buffer of
    /// [`crate::Settings::log_buffer_limit`] lines and [`crate::Settings::log_buffer_bytes`]
    /// bytes, reconnecting when the stream drops. The
    /// session keeps running when another cluster becomes active, until the returned
    /// [`LogSession`] is dropped. Snapshots arrive at most about every 100 ms. Never blocks.
    ///
    /// `subject` is a pod's container ([`LogTarget`]) or a workload's pods
    /// ([`crate::WorkloadTarget`]): every container of every matching pod, merged into one
    /// buffer with each line tagged by pod and container, following pods as they come and go
    /// (see [`crate::PodSetStatus`] for the streams' states).
    pub fn open_logs(
        &self,
        cluster: &str,
        subject: impl Into<LogSubject>,
        options: LogOptions,
    ) -> LogSession {
        self.open_logs_with(cluster, None, subject.into(), options.into())
    }

    /// As [`CoreHandle::open_logs`], for the context's definition at `server`: the server the
    /// tab showing it is labelled with, as the cluster list gave it. A session for a server that
    /// is not the context's confirmed one (a fallback, or one the context has since left) ends
    /// at its first client lookup, so it never reads from another server (UP-06).
    pub fn open_logs_at(
        &self,
        cluster: &str,
        server: Option<&str>,
        subject: impl Into<LogSubject>,
        options: LogOptions,
    ) -> LogSession {
        self.open_logs_with(
            cluster,
            Some(server.map(str::to_owned)),
            subject.into(),
            options.into(),
        )
    }

    /// As [`CoreHandle::open_logs_at`], at `read_on`'s server, and only while the context is
    /// still on the whole definition `read_on` names ([`ReadOn`]).
    pub fn open_logs_read(
        &self,
        cluster: &str,
        read_on: ReadOn,
        subject: impl Into<LogSubject>,
        options: LogOptions,
    ) -> LogSession {
        self.open_logs_on(
            cluster,
            Some(Some(read_on.server.clone())),
            Some(read_on),
            subject.into(),
            options.into(),
        )
    }

    /// As [`CoreHandle::open_logs_read`], of the pod with `uid` only: once another has its name
    /// the session ends, reading nothing of it.
    pub fn open_pod_logs_read(
        &self,
        cluster: &str,
        read_on: ReadOn,
        target: crate::logs::LogTarget,
        uid: String,
        options: LogOptions,
    ) -> LogSession {
        self.open_logs_on(
            cluster,
            Some(Some(read_on.server.clone())),
            Some(read_on),
            target.into(),
            crate::logs::SessionRead::of_pod(options, uid),
        )
    }

    /// Reopens the same log tab at a new range, retaining its server, the definition it was
    /// bound to and its pod identity. A session bound to none is bound to `opened_on`, what its
    /// tab was opened on: the lines read again replace the tab's, so they must be the same user's.
    pub fn reopen_log_range(
        &self,
        session: &LogSession,
        range: crate::LogRange,
        opened_on: Option<ReadOn>,
    ) -> LogSession {
        self.open_logs_on(
            session.cluster(),
            session.server.clone(),
            session.read_on.clone().or(opened_on),
            session.subject.clone(),
            session.read.with_range(range),
        )
    }

    fn open_logs_with(
        &self,
        cluster: &str,
        server: Option<Option<String>>,
        subject: LogSubject,
        read: crate::logs::SessionRead,
    ) -> LogSession {
        self.open_logs_on(cluster, server, None, subject, read)
    }

    fn open_logs_on(
        &self,
        cluster: &str,
        server: Option<Option<String>>,
        read_on: Option<ReadOn>,
        subject: LogSubject,
        read: crate::logs::SessionRead,
    ) -> LogSession {
        let (snapshots, mut rx) = watch::channel(Arc::new(LogSnapshot::connecting()));
        rx.mark_changed();
        let (paused, paused_rx) = watch::channel(false);
        let (retry, retries) = tokio::sync::mpsc::unbounded_channel();
        let id = self.next_subscription.fetch_add(1, Ordering::Relaxed);
        let budget = crate::logs::Budgeted::new(self.log_budget.clone(), id);
        let trim_cutoff = budget.cutoff();
        let _ = self.requests.push(Request::OpenLogs {
            id,
            cluster: cluster.to_owned(),
            server: server.clone().into(),
            member: self.bound.as_deref().cloned(),
            read_on: read_on.clone(),
            disconnects: self.disconnects.of(cluster),
            subject: subject.clone(),
            read: read.clone(),
            snapshots,
            paused: paused_rx,
            budget,
            retries,
        });
        LogSession {
            retry,
            id,
            cluster: cluster.to_owned(),
            subject,
            server,
            read_on,
            read,
            rx,
            paused,
            requests: self.requests.clone(),
            budget: self.log_budget.clone(),
            trim_cutoff,
        }
    }

    /// Starts recording `target` in `namespace` on `cluster` (ADR-0018): its logs, its and its
    /// pods' events and its pods' usage, kept in `recordings.sqlite` until retention removes them.
    /// Recording reads only, through the cluster's existing connection, and is turned on for
    /// that exact connection. Answers with the recording, the running one if `target` is
    /// recorded already. `read` is what the caller read `target` on ([`RecordingRead`]): a
    /// context that has moved or changed since, or an object replaced under the same name, is
    /// refused, never recorded.
    pub fn start_recording(
        &self,
        cluster: &str,
        read: RecordingRead,
        namespace: &str,
        target: crate::recordings::RecordingTarget,
    ) -> impl Future<Output = Result<crate::recordings::RecordingId, String>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self.requests.push(Request::StartRecording {
            cluster: cluster.to_owned(),
            read,
            namespace: namespace.to_owned(),
            target,
            reply,
        });
        async move {
            sent.map_err(|_| "the core is not running".to_owned())?;
            answer
                .await
                .map_err(|_| "the core stopped before answering".to_owned())?
        }
    }

    /// Records by hand a failing workload that automatic recording told as not recorded
    /// ([`Self::auto_recordings`]): its logs from the lead-up on and its failed instances'. It is
    /// bound to the object found under the name now, as an automatic start is. Refused once it is
    /// no longer told, or its cluster is on another definition than `definition`.
    pub fn record_unrecorded(
        &self,
        cluster: &str,
        definition: u64,
        namespace: &str,
        target: crate::recordings::RecordingTarget,
    ) -> impl Future<Output = Result<crate::recordings::RecordingId, String>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self.requests.push(Request::RecordUnrecorded {
            cluster: cluster.to_owned(),
            definition,
            namespace: namespace.to_owned(),
            target,
            reply,
        });
        async move {
            sent.map_err(|_| "the core is not running".to_owned())?;
            answer
                .await
                .map_err(|_| "the core stopped before answering".to_owned())?
        }
    }

    /// Ends a running recording; resolves once it has ended. `false` if it was not running.
    pub fn stop_recording(
        &self,
        id: crate::recordings::RecordingId,
    ) -> impl Future<Output = bool> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self
            .requests
            .push(Request::StopRecording { id, reply })
            .is_ok();
        async move { sent && answer.await.unwrap_or(false) }
    }

    /// Stars recording `id`, so retention keeps it until it is deleted, or unstars it. Touches
    /// only the local store, never a cluster.
    pub fn star_recording(
        &self,
        id: crate::recordings::RecordingId,
        starred: bool,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self
            .requests
            .push(Request::StarRecording { id, starred, reply });
        async move {
            sent.map_err(|_| "the core is not running".to_owned())?;
            answer
                .await
                .map_err(|_| "the core stopped before answering".to_owned())?
        }
    }

    /// Deletes recording `id` and everything it holds from the local store. Refused while it
    /// is running: stop it first. Touches only the local store, never a cluster.
    pub fn delete_recording(
        &self,
        id: crate::recordings::RecordingId,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self.requests.push(Request::DeleteRecording { id, reply });
        async move {
            sent.map_err(|_| "the core is not running".to_owned())?;
            answer
                .await
                .map_err(|_| "the core stopped before answering".to_owned())?
        }
    }

    /// Asks `recordings.sqlite` `query`, reading only: no cluster is asked, and a store another
    /// Flint writes is read without changing it. A store never made has no recordings.
    pub fn query_recordings(
        &self,
        query: crate::recordings::Query,
    ) -> impl Future<Output = Result<crate::recordings::Answer, String>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self
            .requests
            .push(Request::QueryRecordings { query, reply });
        async move {
            sent.map_err(|_| "the core is not running".to_owned())?;
            answer
                .await
                .map_err(|_| "the core stopped before answering".to_owned())?
        }
    }

    /// The recordings this Flint runs now, oldest first, as they change: a recording starting
    /// or ending from any cause (a Stop, an automatic start, its workload replaced, its context
    /// changed) is sent at once. What the screens read for whether an object is recorded.
    pub fn running_recordings(
        &self,
    ) -> tokio::sync::watch::Receiver<Arc<[crate::recordings::RunningRecording]>> {
        self._runtime.1.watch()
    }

    /// Changes whenever what a recording did not capture has changed (rows lost, a starred
    /// recording full, pods left out), so a list on screen can be read again. It names the full
    /// ones, which run but store nothing more.
    pub fn recording_losses(
        &self,
    ) -> tokio::sync::watch::Receiver<crate::recordings::RecordingLosses> {
        self._runtime.1.watch_losses()
    }

    /// How automatic recording stands, as it changes: how many of its recordings run, and the
    /// workloads that fail now and are not recorded, with why.
    pub fn auto_recordings(
        &self,
    ) -> tokio::sync::watch::Receiver<crate::recordings::AutoRecordings> {
        self._runtime.1.watch_auto()
    }

    /// Every recording, newest first ([`Self::query_recordings`]).
    pub fn list_recordings(
        &self,
    ) -> impl Future<Output = Result<Vec<crate::recordings::RecordingSummary>, String>> + Send + 'static
    {
        let answer = self.query_recordings(crate::recordings::Query::List);
        async move {
            match answer.await? {
                crate::recordings::Answer::List(listed) => Ok(listed),
                _ => Err("the store answered another question".to_owned()),
            }
        }
    }

    /// What recording `id` holds from `from_ms` up to `to_ms`, oldest first, at most `limit`
    /// rows of each kind.
    pub fn read_recording(
        &self,
        id: crate::recordings::RecordingId,
        from_ms: i64,
        to_ms: i64,
        limit: usize,
    ) -> impl Future<Output = Result<crate::recordings::Contents, String>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self.requests.push(Request::ReadRecording {
            id,
            range: (from_ms, to_ms, limit),
            reply,
        });
        async move {
            sent.map_err(|_| "the core is not running".to_owned())?;
            answer
                .await
                .map_err(|_| "the core stopped before answering".to_owned())?
        }
    }

    /// The memory budget all log sessions share (`log_total_mib`), for tests and diagnostics.
    pub fn log_budget(&self) -> &crate::logs::LogBudget {
        &self.log_budget
    }

    /// Brings `search` up to date with `lines` on the core's threads (see [`LogSearch`]). Use it
    /// for the first scan of a new query over a full buffer; later updates while following
    /// scan only new lines and are cheap enough to run anywhere. Works on any executor.
    pub fn search_logs(
        &self,
        mut search: LogSearch,
        lines: LogLines,
    ) -> impl Future<Output = LogSearch> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let query = search.query().clone();
        self.runtime.spawn_blocking(move || {
            search.update(&lines);
            let _ = tx.send(search);
        });
        async move { rx.await.unwrap_or_else(|_| LogSearch::new(query)) }
    }

    /// Brings `filter` up to date with `lines` on the core's threads (see [`LogFilter`]): for
    /// the first scan of a new filter over a full buffer. Later updates while following scan
    /// only new lines. Works on any executor.
    pub fn filter_logs(
        &self,
        mut filter: LogFilter,
        lines: LogLines,
    ) -> impl Future<Output = LogFilter> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let spec = filter.spec().clone();
        self.runtime.spawn_blocking(move || {
            filter.update(&lines);
            let _ = tx.send(filter);
        });
        async move { rx.await.unwrap_or_else(|_| LogFilter::new(spec)) }
    }

    /// Opens an exec session (a shell in a container, by default) on a connected cluster. The
    /// session runs on its own task: it keeps running when the active cluster changes, and ends
    /// when it is closed or dropped. When the cluster is not connected, it fails at once. Never
    /// blocks.
    pub fn exec(&self, request: ExecRequest) -> ExecSession {
        // Someone opened or restarted a shell: as a retry, it may run the cluster's resting exec
        // auth plugin again (the cached client may hold it back after a timed-out refresh).
        crate::auth_plugin::retry_now(&request.cluster);
        let (session, channels) = ExecSession::new(request.clone());
        let client = self.write_client(&request.cluster, request.server.clone(), request.on);
        let requests = self.requests.clone();
        let cluster = request.cluster.clone();
        let on = request.on;
        let admitted = self.bound.clone();
        self.runtime.spawn(async move {
            let client = client.await.and_then(|(client, pin)| match &admitted {
                Some(member) if !member.holds(&cluster, &pin) => Err(WriteRefusal::Stale {
                    cluster: cluster.to_string(),
                }),
                _ => Ok((client, pin)),
            });
            let client = client.map(|(client, pin)| {
                let launch = launch_check(requests.clone(), cluster.clone(), pin.clone(), on);
                let check = context_check(requests, cluster, pin);
                (client, ContextWatch::new(check, launch, RECHECK_EVERY))
            });
            crate::exec::start(client, request, channels).await;
        });
        session
    }

    /// Starts a port-forward on a connected cluster, through the same gate as [`Self::exec`]. It
    /// listens on `127.0.0.1` only and ends when stopped or dropped, or when the gate refuses.
    /// Never blocks.
    pub fn port_forward(&self, request: ForwardRequest) -> PortForward {
        let (forward, channels) = PortForward::new(request.clone());
        let requests = self.requests.clone();
        let admitted = self.bound.clone();
        self.runtime.spawn(async move {
            let (reply, answer) = oneshot::channel();
            let asked = requests.send(Request::AdmitForward {
                cluster: request.cluster.clone(),
                server: request.server.clone().into(),
                on: request.on,
                target: format!(
                    "{} port {} in {}",
                    request.target, request.remote_port, request.namespace
                ),
                admitted: admitted.clone(),
                reply,
            });
            let admission = async {
                asked
                    .await
                    .map_err(|_| WriteError::from(WriteRefusal::Stopped))?;
                answer.await.unwrap_or(Err(WriteRefusal::Stopped.into()))
            };
            let Some(admission) = channels.unless_stopped(admission).await else {
                channels.say_stopped();
                return;
            };
            match admission {
                Ok(grant) => {
                    let dialer = Arc::new(crate::port_forward::KubeDialer::new(
                        requests,
                        request.clone(),
                        grant,
                        admitted,
                    ));
                    crate::port_forward::run(dialer, request, channels).await;
                }
                Err(refusal) => crate::port_forward::refuse(&channels, &refusal),
            }
        });
        forward
    }

    /// The read client a Helm read on `cluster` at `pin` uses, in one step with checking it may
    /// go on.
    fn helm_client(
        &self,
        cluster: &str,
        pin: HelmPin,
    ) -> impl Future<Output = Result<kube::Client, HelmError>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::HelmClient {
            cluster: cluster.to_owned(),
            pin,
            member: self.bound.as_deref().cloned(),
            reply,
        });
        async move {
            if sent.is_err() {
                return Err(HelmError::Stopped);
            }
            rx.await.unwrap_or(Err(HelmError::Stopped))
        }
    }

    /// Pins a Helm view to `cluster`'s definition as of this call. It holds even if the cluster
    /// can't be read yet: every read is checked against it, so a view never moves to a
    /// definition that came later.
    pub fn helm_pin(
        &self,
        cluster: &str,
    ) -> impl Future<Output = Result<HelmPin, HelmError>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::HelmPin {
            cluster: cluster.to_owned(),
            reply,
        });
        async move {
            if sent.is_err() {
                return Err(HelmError::Stopped);
            }
            rx.await.map_err(|_| HelmError::Stopped)
        }
    }

    /// A new pin for a Helm view on `cluster` whose reads at `old` say [`HelmError::Ended`], for
    /// when a person asks to go on after a disconnect. Refused, saying why, unless the cluster
    /// still has the very definition `old` was taken on, with no change or fallback since. Reads
    /// nothing; every read at the new pin is checked as any other.
    pub fn helm_pin_again(
        &self,
        cluster: &str,
        old: &HelmPin,
    ) -> impl Future<Output = Result<HelmPin, HelmError>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::HelmPinAgain {
            cluster: cluster.to_owned(),
            old: old.clone(),
            member: self.bound.as_deref().cloned(),
            reply,
        });
        async move {
            if sent.is_err() {
                return Err(HelmError::Stopped);
            }
            rx.await.unwrap_or(Err(HelmError::Stopped))
        }
    }

    /// Runs one read-only Helm query on `cluster` with its read client, only while it is still
    /// the definition `pin` was taken on: checked before the read, throughout it, and before its
    /// answer is given. A change ends the read, and so does dropping the future. Works on any
    /// executor.
    pub fn helm_read(
        &self,
        cluster: &str,
        pin: &HelmPin,
        query: HelmQuery,
    ) -> impl Future<Output = Result<HelmOutput, HelmError>> + Send + 'static {
        self.helm_read_limited(cluster, pin, query, crate::helm::READ_TIMEOUT)
    }

    /// [`Self::helm_read`] with `limit` in place of its time limit, so a test can run out of it.
    #[cfg(feature = "test-support")]
    pub fn helm_read_within(
        &self,
        cluster: &str,
        pin: &HelmPin,
        query: HelmQuery,
        limit: Duration,
    ) -> impl Future<Output = Result<HelmOutput, HelmError>> + Send + 'static {
        self.helm_read_limited(cluster, pin, query, limit)
    }

    fn helm_read_limited(
        &self,
        cluster: &str,
        pin: &HelmPin,
        query: HelmQuery,
        limit: Duration,
    ) -> impl Future<Output = Result<HelmOutput, HelmError>> + Send + 'static {
        let client = self.helm_client(cluster, pin.clone());
        let after = self.clone();
        let cluster = cluster.to_owned();
        let pin = pin.clone();
        let run = spawn_aborting(&self.runtime, async move {
            let client = client.await?;
            let output = tokio::select! {
                output = crate::helm::run(&client, &query, limit) => output?,
                refused = after.helm_refused(&cluster, &pin) => return Err(refused),
            };
            after.helm_client(&cluster, pin).await?;
            Ok(output)
        });
        async move { run.await.unwrap_or(Err(HelmError::Stopped)) }
    }

    /// Resolves once a Helm read on `cluster` at `pin` may no longer go on.
    async fn helm_refused(&self, cluster: &str, pin: &HelmPin) -> HelmError {
        loop {
            tokio::time::sleep(crate::helm::RECHECK_EVERY).await;
            if let Err(refused) = self.helm_client(cluster, pin.clone()).await {
                return refused;
            }
        }
    }

    /// The client for an action that changes `cluster` or runs code in it, with the context's
    /// pin: refused while the cluster is protected (ADR-0015) or not connected.
    /// Never blocks.
    pub(crate) fn write_client(
        &self,
        cluster: &str,
        server: Option<Option<String>>,
        on: Option<SlotBinding>,
    ) -> impl Future<Output = Result<(GatedClient, ContextPin), WriteRefusal>> + Send + 'static
    {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::WriteClient {
            cluster: cluster.to_owned(),
            server: server.into(),
            on,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err(WriteRefusal::Stopped);
            }
            rx.await.unwrap_or(Err(WriteRefusal::Stopped))
        }
    }

    /// [`Self::write_client`] for one request of a reviewed write, with the credential of the
    /// connection that client belongs to, read in the same step.
    /// With `on`, refused unless the context is still on that slot and definition.
    pub(crate) fn bound_write_client(
        &self,
        cluster: &str,
        server: ServerExpectation,
        on: Option<SlotBinding>,
    ) -> impl Future<Output = Result<BoundWriteClient, WriteError>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::BoundWriteClient {
            cluster: cluster.to_owned(),
            server,
            on,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err(WriteRefusal::Stopped.into());
            }
            rx.await.unwrap_or(Err(WriteRefusal::Stopped.into()))
        }
    }

    /// Whether a write may go out on `pin`: the context still names its server, confirmed, on
    /// the pinned definition, and the gate allows changes there.
    pub(crate) fn check_write_pin(
        &self,
        cluster: &ClusterId,
        pin: ContextPin,
    ) -> impl Future<Output = Result<(), WriteError>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let requests = self.requests.clone();
        let cluster = cluster.clone();
        async move {
            requests
                .send(Request::CheckWritePin {
                    cluster,
                    pin,
                    reply,
                })
                .await
                .map_err(|_| WriteRefusal::Stopped)?;
            rx.await.unwrap_or(Err(WriteRefusal::Stopped.into()))
        }
    }

    /// Runs `task` on the core's runtime, for callers on another executor. Dropping the returned
    /// future aborts it.
    pub(crate) fn on_runtime<T: Send + 'static>(
        &self,
        task: impl Future<Output = T> + Send + 'static,
    ) -> impl Future<Output = Option<T>> + Send + 'static {
        spawn_aborting(&self.runtime, task)
    }

    /// Unlocks `cluster` at `server` (the URL the user confirmed) until Flint quits or
    /// [`CoreHandle::lock`] (ADR-0015). It takes effect at once. If the context now points
    /// elsewhere, the unlock does not cover it: the pin is to `server`.
    pub fn unlock(&self, cluster: &str, server: &str) {
        self.unlocks.unlock(cluster, server);
    }

    /// Locks `cluster` again (Lock Again). Sessions already running keep running; nothing new
    /// that changes the cluster starts. Returns whether it was unlocked.
    pub fn lock(&self, cluster: &str) -> bool {
        self.unlocks.lock(cluster)
    }

    /// Trusts `cluster` at `server` (the URL the user confirmed), written to `settings.toml`
    /// through [`Command::SetTrusted`]. A revocation of its trust earlier in the session is
    /// lifted once the core has checked the server and saved the pin, not before.
    pub fn trust(&self, cluster: &str, server: &str) {
        let request = self.unlocks.request_trust(cluster);
        self.send(Command::SetTrusted {
            cluster: cluster.to_owned(),
            server: Some(server.to_owned()),
            request,
        });
    }

    /// Stops trusting `cluster` and locks it: from this moment nothing new that changes the
    /// cluster starts, before `settings.toml` is written (commands and the core's gate take
    /// separate queues), and no Trust written before then lifts it. Shells already open keep
    /// running.
    ///
    /// Returns the request's number, which `Event::SettingsChanged` reports once it is done.
    pub fn untrust(&self, cluster: &str) -> u64 {
        let request = self.unlocks.revoke_trust(cluster);
        self.send(Command::SetTrusted {
            cluster: cluster.to_owned(),
            server: None,
            request,
        });
        request
    }

    /// The session's unlocks, for showing each cluster's [`crate::Protection`].
    pub fn unlocks(&self) -> &SessionUnlocks {
        &self.unlocks
    }

    /// Which contexts the core holds now, for showing. The write gate does not read this.
    pub fn definition_holds(&self) -> &crate::recheck::DefinitionHolds {
        &self.holds
    }

    /// Lists the pods of a workload (or a label selector) in `namespace` on a connected
    /// cluster, once and sorted by name, so a front end can open a shell in one of them
    /// ([`WorkloadPod::first_ready`]). [`Freshness::Cached`] reads the API server's cache, for
    /// showing; [`Freshness::Current`] is a quorum read, for acting. Never blocks; the future
    /// works on any executor and fails if the cluster is not connected, the workload is missing,
    /// the selector is empty or the list is refused. Dropping the future stops the request.
    pub fn workload_pods(
        &self,
        cluster: &str,
        namespace: &str,
        pods: PodSet,
        freshness: Freshness,
    ) -> impl Future<Output = Result<Vec<WorkloadPod>, String>> + Send + 'static {
        self.list_workload_pods(cluster, None, namespace, pods, freshness)
    }

    /// [`Self::workload_pods`], only while `cluster` is still the definition `pin` was taken
    /// from: the core checks that as it hands over the client, so a refused read sends nothing.
    pub fn workload_pods_at(
        &self,
        cluster: &str,
        pin: &ReadPin,
        namespace: &str,
        pods: PodSet,
        freshness: Freshness,
    ) -> impl Future<Output = Result<Vec<WorkloadPod>, String>> + Send + 'static {
        self.list_workload_pods(cluster, Some(pin.clone()), namespace, pods, freshness)
    }

    fn list_workload_pods(
        &self,
        cluster: &str,
        pin: Option<ReadPin>,
        namespace: &str,
        pods: PodSet,
        freshness: Freshness,
    ) -> impl Future<Output = Result<Vec<WorkloadPod>, String>> + Send + 'static {
        let client = self.read_client_at(cluster, pin);
        let namespace = namespace.to_owned();
        let listed = spawn_aborting(&self.runtime, async move {
            crate::logs::list_workload_pods(client.await?, &namespace, &pods, freshness)
                .await
                .map_err(|e| e.message)
        });
        async move {
            listed
                .await
                .unwrap_or_else(|| Err("the core stopped before answering".to_owned()))
        }
    }

    /// Lists the External Secrets resources `kinds` names on a connected cluster, only while it
    /// is not paused and is still the definition `pin` was taken from: the core checks that as
    /// it hands out the client, so a refused read sends no request. No target Secret is
    /// checked ([`Self::external_secret_targets`] does that). Never fails as a whole: a kind
    /// that cannot be listed is reported as unreadable. Works on any executor; dropping the
    /// future stops the requests.
    pub fn external_secrets(
        &self,
        cluster: &str,
        pin: &ReadPin,
        kinds: crate::external_secrets::EsoKinds,
    ) -> impl Future<Output = Result<crate::external_secrets::Inventory, PinnedReadError>> + Send + 'static
    {
        let client = self.pinned_read_client(cluster, pin);
        let read = spawn_aborting(&self.runtime, async move {
            let client = client.await?;
            Ok(crate::external_secrets::read_kinds_within(
                &client,
                &kinds,
                crate::external_secrets::READ_DEADLINE,
            )
            .await)
        });
        async move {
            read.await
                .unwrap_or_else(|| Err(PinnedReadError::stopped()))
        }
    }

    /// Whether each of `targets` (namespace and name) exists, names only and never values (see
    /// [`external_secrets`](crate::external_secrets)), on the terms of
    /// [`Self::external_secrets`]. A target not checked within
    /// [`TARGET_CHECKS_DEADLINE`](crate::external_secrets::TARGET_CHECKS_DEADLINE) is unknown.
    pub fn external_secret_targets(
        &self,
        cluster: &str,
        pin: &ReadPin,
        targets: std::collections::BTreeSet<(String, String)>,
    ) -> impl Future<Output = Result<crate::external_secrets::SecretPresence, PinnedReadError>>
    + Send
    + 'static {
        let client = self.pinned_read_client(cluster, pin);
        let read = spawn_aborting(&self.runtime, async move {
            let client = client.await?;
            Ok(crate::external_secrets::check_targets_within(
                &client,
                targets,
                crate::external_secrets::READ_DEADLINE,
                crate::external_secrets::TARGET_CHECKS_DEADLINE,
            )
            .await)
        });
        async move {
            read.await
                .unwrap_or_else(|| Err(PinnedReadError::stopped()))
        }
    }

    /// The cluster's read client, only while it is not paused and is still the definition
    /// `pin` was taken from, checked in the same step as the client is taken.
    fn pinned_read_client(
        &self,
        cluster: &str,
        pin: &ReadPin,
    ) -> impl Future<Output = Result<kube::Client, PinnedReadError>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = match self.read_binding(cluster) {
            Err(why) => Err(why),
            Ok(_) => self
                .requests
                .push(Request::PinnedClient {
                    cluster: cluster.to_owned(),
                    pin: pin.clone(),
                    reply,
                })
                .map_err(|_| "the core is not running".to_owned()),
        };
        async move {
            sent.map_err(PinnedReadError::Failed)?;
            rx.await.unwrap_or_else(|_| Err(PinnedReadError::stopped()))
        }
    }

    /// The newest Job of CronJob `cronjob` (UID `uid`) in `namespace`, read once with how many of
    /// its pods are left, or `None` when it has created none (or they are gone). Read only while
    /// `cluster` is still the definition `pin` was taken from (and, on a handle bound to a set's
    /// member, still that member). Never blocks; the future works on any executor, fails if the
    /// cluster is not connected or a list is refused, and stops the requests when dropped.
    pub fn latest_cronjob_job(
        &self,
        cluster: &str,
        pin: &ReadPin,
        namespace: &str,
        cronjob: &str,
        uid: &str,
        freshness: Freshness,
    ) -> impl Future<Output = Result<Option<crate::LatestJob>, String>> + Send + 'static {
        let client = self.read_client_at(cluster, Some(pin.clone()));
        let namespace = namespace.to_owned();
        let cronjob = cronjob.to_owned();
        let uid = uid.to_owned();
        let found = spawn_aborting(&self.runtime, async move {
            crate::logs::latest_cronjob_job(client.await?, &namespace, &cronjob, &uid, freshness)
                .await
                .map_err(|e| e.message)
        });
        async move {
            found
                .await
                .unwrap_or_else(|| Err("the core stopped before answering".to_owned()))
        }
    }

    /// The client for a one-off read of `cluster`, through the member this handle is bound to;
    /// refused unless `cluster` is still on `pin` when one is given.
    fn read_client_at(
        &self,
        cluster: &str,
        pin: Option<ReadPin>,
    ) -> impl Future<Output = Result<kube::Client, String>> + Send + 'static {
        let requests = self.requests.clone();
        let binding = self.read_binding(cluster);
        let cluster = cluster.to_owned();
        async move {
            const STOPPED: &str = "the core stopped before answering";
            const NOT_RUNNING: &str = "the core is not running";
            match (binding?, pin) {
                (Some(member), pin) => {
                    let (reply, rx) = oneshot::channel();
                    requests
                        .push(Request::MemberClient { member, pin, reply })
                        .map_err(|_| NOT_RUNNING.to_owned())?;
                    rx.await.unwrap_or_else(|_| Err(STOPPED.to_owned()))
                }
                (None, Some(pin)) => {
                    let (reply, rx) = oneshot::channel();
                    requests
                        .push(Request::PinnedClient {
                            cluster: cluster.clone(),
                            pin,
                            reply,
                        })
                        .map_err(|_| NOT_RUNNING.to_owned())?;
                    match rx.await {
                        Ok(Ok(client)) => Ok(client),
                        Ok(Err(PinnedReadError::Changed)) => {
                            Err(format!("\"{cluster}\" changed since this view opened."))
                        }
                        // A paused context gives no client, as a disconnected one doesn't.
                        Ok(Err(PinnedReadError::Paused)) => {
                            Err(format!("\"{cluster}\" is not connected"))
                        }
                        Ok(Err(PinnedReadError::Failed(why))) => Err(why),
                        Err(_) => Err(STOPPED.to_owned()),
                    }
                }
                (None, None) => {
                    let (reply, rx) = oneshot::channel();
                    requests
                        .push(Request::Client {
                            cluster: cluster.clone(),
                            reply,
                        })
                        .map_err(|_| NOT_RUNNING.to_owned())?;
                    rx.await
                        .map_err(|_| STOPPED.to_owned())?
                        .ok_or_else(|| format!("\"{cluster}\" is not connected"))
                }
            }
        }
    }

    /// Sends a command. Never blocks, and is never dropped for a full queue: commands are taken
    /// in the order sent (`core_queue`). Commands sent after the core stopped are
    /// dropped.
    pub fn send(&self, command: Command) {
        // Ending a grant does not wait its turn behind a save the queue may be stuck on.
        let ends = match &command {
            // A cluster that stays watched keeps its watch's grant; what else ran under its
            // consent, and its port-forwards, end now.
            Command::DisconnectCluster(cluster) if self.kept.kept_by_saved_choice(cluster) => {
                self.kept.end_foreground(cluster);
                self.forwards.end_cluster(cluster);
                None
            }
            Command::RevokeBackgroundSignIn(cluster)
            | Command::DisconnectCluster(cluster)
            | Command::SetSessionKeepWatching {
                cluster,
                choice: crate::keep_watching::SessionKeepWatching::Off { .. },
            } => Some(cluster.clone()),
            // The saved choice off ends the sign-in at once; port-forwards of a cluster the
            // session keeps watching go on (#962).
            Command::SetKeepWatching {
                cluster,
                definition: None,
            } => {
                self.kept.saved_off(&self.forwards, cluster);
                None
            }
            // Using the saved choice again is an Off for a cluster kept for the session alone
            // (#962). A save still queued that turns it on finds its consent ended: the later
            // choice wins, and nothing runs without being turned on again.
            Command::SetSessionKeepWatching {
                cluster,
                choice: crate::keep_watching::SessionKeepWatching::UseSaved,
            } if self.kept.kept_for_session_only(cluster) => Some(cluster.clone()),
            _ => None,
        };
        if let Some(cluster) = ends {
            self.end_kept_grant(&cluster);
        }
        if let Command::DisconnectCluster(cluster) = &command {
            self.disconnects.bump(cluster);
        }
        // Nor does a Stop or a Cancel: a run still waiting for the sign-in slot never starts.
        match &command {
            Command::StopSignInQueue(queue) => self.kept.stop_sign_ins(*queue),
            Command::CancelSignIn(cluster) => self.kept.cancel_sign_in(cluster),
            _ => {}
        }
        // A saved Off sent after it, before it is handled, leaves the port-forwards to it.
        if let Command::SetSessionKeepWatching { cluster, .. } = &command {
            self.kept.session_sent(cluster);
        }
        if self.commands.push(command).is_err() {
            tracing::warn!("core is not running; command dropped");
        }
    }

    /// Ends `cluster`'s keep-watching grant and its port-forwards now, without the manager's
    /// queue: what keep watching turned off, the background sign-in turned off and a disconnect
    /// all do first.
    fn end_kept_grant(&self, cluster: &str) {
        self.kept.revoke(cluster);
        self.forwards.end_cluster(cluster);
    }

    /// The event stream ([`crate::events`]): latest state per kind and cluster, and recent
    /// errors. Each event goes to one reader. The handle does not keep the stream open: once
    /// every reader is dropped, the core stops queueing events.
    pub fn events(&self) -> crate::events::Events {
        self.events.events()
    }
}

/// A live list of one kind on one cluster, from [`CoreHandle::subscribe`].
///
/// The core publishes immutable snapshots; this only ever holds the newest, so a slow reader
/// skips intermediate states instead of queueing them. Dropping it unsubscribes.
pub struct Subscription {
    id: u64,
    cluster: ClusterId,
    kind: KindId,
    /// `None` only while dropping, so the receiver is gone before the manager hears about it.
    rx: Option<watch::Receiver<Arc<KindSnapshot>>>,
    requests: crate::core_queue::CoreQueue<Request>,
}

impl Subscription {
    fn rx(&self) -> &watch::Receiver<Arc<KindSnapshot>> {
        self.rx.as_ref().expect("set until drop")
    }

    fn rx_mut(&mut self) -> &mut watch::Receiver<Arc<KindSnapshot>> {
        self.rx.as_mut().expect("set until drop")
    }

    /// The cluster this subscription lists.
    pub fn cluster(&self) -> &str {
        &self.cluster
    }

    /// The kind this subscription lists.
    pub fn kind(&self) -> &KindId {
        &self.kind
    }

    /// Waits until a snapshot newer than the last one read with [`Subscription::latest`] is
    /// published. Returns `false` once the core has stopped. Works on any executor.
    pub async fn changed(&mut self) -> bool {
        self.rx_mut().changed().await.is_ok()
    }

    /// The newest snapshot, marking it as seen.
    pub fn latest(&mut self) -> Arc<KindSnapshot> {
        self.rx_mut().borrow_and_update().clone()
    }

    /// The newest snapshot, without marking it as seen.
    pub fn peek(&self) -> Arc<KindSnapshot> {
        self.rx().borrow().clone()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // Drop the receiver first: the manager releases the hub only when nobody listens.
        self.rx = None;
        let _ = self.requests.push(Request::Unsubscribe { id: self.id });
    }
}

/// An overview on show, from [`CoreHandle::open_overview_on`]. Dropping it ends its binding.
#[derive(Debug)]
pub struct OverviewInterest {
    id: u64,
    requests: crate::core_queue::CoreQueue<Request>,
    /// Set by [`CoreHandle::open_overview_on`].
    bound: Option<BoundOverview>,
}

/// Where an overview opened on one slot reads its feed.
#[derive(Debug)]
struct BoundOverview {
    cluster: ClusterId,
    board: crate::telemetry::TelemetryBoard,
    live: watch::Receiver<bool>,
}

impl OverviewInterest {
    /// The feed of the slot this overview was opened on. `None` until the core registers it, and
    /// for good once that slot is replaced. The core clears the mark before it lists a later
    /// slot's feed, so the mark is read after the feed.
    pub fn telemetry(&self) -> Option<crate::telemetry::ClusterTelemetry> {
        let bound = self.bound.as_ref()?;
        let telemetry = bound.board.get(&bound.cluster);
        (*bound.live.borrow()).then_some(telemetry).flatten()
    }

    /// Resolves once the core has registered this overview, or will never do so.
    pub fn registered(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        let live = self.bound.as_ref().map(|bound| bound.live.clone());
        async move {
            if let Some(mut live) = live {
                let _ = live.wait_for(|registered| *registered).await;
            }
        }
    }
}

impl Drop for OverviewInterest {
    fn drop(&mut self) {
        let _ = self.requests.push(Request::CloseOverview { id: self.id });
    }
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("cluster", &self.cluster)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// A running log session, from [`CoreHandle::open_logs`]. Holds only the newest snapshot, so a
/// slow reader skips intermediate ones. Dropping it stops the session.
pub struct LogSession {
    retry: tokio::sync::mpsc::UnboundedSender<crate::logs::StreamRetry>,
    id: u64,
    cluster: ClusterId,
    subject: LogSubject,
    server: Option<Option<String>>,
    read_on: Option<ReadOn>,
    read: crate::logs::SessionRead,
    rx: watch::Receiver<Arc<LogSnapshot>>,
    paused: watch::Sender<bool>,
    requests: crate::core_queue::CoreQueue<Request>,
    budget: Arc<crate::logs::LogBudget>,
    trim_cutoff: Arc<AtomicU64>,
}

impl LogSession {
    /// The cluster the session reads from, whichever cluster is active.
    pub fn cluster(&self) -> &str {
        &self.cluster
    }

    /// What the session reads.
    pub fn subject(&self) -> &LogSubject {
        &self.subject
    }

    /// The pod container a pod session reads; `None` for a workload session.
    pub fn target(&self) -> Option<&LogTarget> {
        match &self.subject {
            LogSubject::Pod(target) => Some(target),
            LogSubject::Workload(_) => None,
        }
    }

    /// The server this tab requested, if it opened with an explicit server selection.
    pub fn pinned_server(&self) -> Option<Option<&str>> {
        self.server.as_ref().map(Option::as_deref)
    }

    pub fn options(&self) -> &LogOptions {
        &self.read.options
    }

    /// The whole definition the session is bound to, if it was opened on one
    /// ([`CoreHandle::open_logs_read`]).
    pub fn read_on(&self) -> Option<&ReadOn> {
        self.read_on.as_ref()
    }

    /// The uid of the pod a pod session reads, once it was looked up: `Some(None)` when it could
    /// not be, so the pod goes by its name alone. `None` before that, and for a workload session.
    pub fn pod_uid(&self) -> Option<Option<&str>> {
        self.target()?;
        self.read.pod_pin.get().map(Option::as_deref)
    }

    /// Waits until a snapshot newer than the last one read with [`LogSession::latest`] is
    /// published. The first call resolves at once. Returns `false` once the core has stopped.
    /// Works on any executor.
    pub async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }

    /// The newest snapshot, marking it as seen.
    pub fn latest(&mut self) -> Arc<LogSnapshot> {
        self.rx.borrow_and_update().clone()
    }

    /// The newest snapshot, without marking it as seen.
    pub fn peek(&self) -> Arc<LogSnapshot> {
        self.rx.borrow().clone()
    }

    /// A second reader of this session's snapshots, for a task that waits on them while the
    /// owner keeps the session (to pause it, and to stop it by dropping it). It starts with the
    /// newest snapshot unseen, and it does not keep the session running: once the session is
    /// dropped, [`LogUpdates::changed`] returns `false`.
    pub fn updates(&self) -> LogUpdates {
        let mut rx = self.rx.clone();
        rx.mark_changed();
        LogUpdates { rx }
    }

    /// Pauses (`true`) or resumes delivery. While paused, snapshots keep the lines shown when
    /// the session was paused and count the lines held back; the buffer keeps filling (and
    /// evicting), so nothing is lost unless it overflows. Resuming shows everything at once.
    pub fn set_paused(&self, paused: bool) {
        self.paused.send_replace(paused);
    }

    pub fn is_paused(&self) -> bool {
        *self.paused.borrow()
    }

    /// Reads one stream of a workload session again, if it is the one listed (`uid` is the
    /// pod's, as [`crate::StreamStatus::uid`] says) and ended on an error. No other stream is
    /// touched. Does nothing for a pod session, or when the stream is not failed by the time
    /// the core takes the request.
    pub fn retry_stream(&self, pod: &str, uid: &str, container: &str) {
        let _ = self.retry.send(crate::logs::StreamRetry {
            pod: pod.to_owned(),
            uid: uid.to_owned(),
            container: container.to_owned(),
        });
    }

    /// Whether [`LogSession::retry_stream`] can still reach the session: not once it was stopped
    /// (its cluster disconnected) or the core has stopped. A tab whose session ended this way
    /// is reopened to read again.
    pub fn can_retry(&self) -> bool {
        !self.retry.is_closed()
    }

    /// Whether this session's tab is the one shown. The shared log memory budget trims the
    /// sessions viewed least recently first and never the shown one (see
    /// [`crate::logs::LogBudget`]).
    pub fn set_shown(&self, shown: bool) {
        self.budget.set_shown(self.id, shown);
    }

    /// The first line the shared budget left this session. A snapshot older than the latest
    /// trim can still start before it, so a front end drops those rows before drawing them.
    /// Takes no lock. Once [`LogSession::set_shown`] has returned, no trim of this tab is under
    /// way, so the value read then holds for the frame drawn next.
    pub fn trim_cutoff(&self) -> u64 {
        self.trim_cutoff.load(Ordering::Acquire)
    }

    /// Whether [`LogSession::set_shown`] last said this tab is shown (once the core has started
    /// the session).
    pub fn is_shown(&self) -> bool {
        self.budget.is_shown(self.id)
    }
}

/// Reads a [`LogSession`]'s snapshots from elsewhere; see [`LogSession::updates`].
#[derive(Debug)]
pub struct LogUpdates {
    rx: watch::Receiver<Arc<LogSnapshot>>,
}

impl LogUpdates {
    /// Waits until a snapshot newer than the last one read with [`LogUpdates::latest`] is
    /// published. Returns `false` once the session is closed or the core has stopped. Works on
    /// any executor.
    pub async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }

    /// The newest snapshot, marking it as seen.
    pub fn latest(&mut self) -> Arc<LogSnapshot> {
        self.rx.borrow_and_update().clone()
    }
}

impl Drop for LogSession {
    fn drop(&mut self) {
        let _ = self.requests.push(Request::CloseLogs { id: self.id });
    }
}

impl std::fmt::Debug for LogSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogSession")
            .field("cluster", &self.cluster)
            .field("subject", &self.subject)
            .field("options", self.options())
            .finish_non_exhaustive()
    }
}

struct RuntimeGuard(
    Option<tokio::runtime::Runtime>,
    crate::manager::RecordingsShared,
);

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            // Recordings end and their rows are saved first, for up to a few seconds. Only off
            // the runtime: inside one (an async test) waiting is not possible, and they end at
            // the next open as before.
            if tokio::runtime::Handle::try_current().is_err() {
                let recordings = self.1.clone();
                rt.block_on(async {
                    let closing = recordings.close();
                    let _ =
                        tokio::time::timeout(crate::manager::RECORDINGS_CLOSE_WAIT, closing).await;
                });
            }
            // `shutdown_background` does not block, so dropping the handle is safe from any
            // context, including the UI thread and async tests.
            rt.shutdown_background();
        }
    }
}

/// Asks the cluster manager whether `cluster` changed since `pin`, for a session pinned there.
/// While the core is busy or stopped, the session goes on: it has its own client.
fn context_check(
    requests: crate::core_queue::CoreQueue<Request>,
    cluster: ClusterId,
    pin: ContextPin,
) -> ContextCheck {
    Arc::new(move || {
        let (reply, rx) = oneshot::channel();
        let sent = requests.push(Request::CheckContext {
            cluster: cluster.clone(),
            pin: pin.clone(),
            reply,
        });
        Box::pin(async move {
            if sent.is_err() {
                return None;
            }
            rx.await.ok().flatten()
        })
    })
}

/// Asks the cluster manager's write gate about `cluster` as pinned at `pin`, and bound to `on` if
/// set, each time it is called. With the core gone, the answer is a refusal.
pub(crate) fn launch_check(
    requests: crate::core_queue::CoreQueue<Request>,
    cluster: ClusterId,
    pin: ContextPin,
    on: Option<SlotBinding>,
) -> LaunchCheck {
    Arc::new(move || {
        let requests = requests.clone();
        let cluster = cluster.clone();
        let pin = pin.clone();
        Box::pin(async move {
            let (reply, rx) = oneshot::channel();
            requests
                .send(Request::CheckWriteGate {
                    cluster,
                    pin,
                    on,
                    reply,
                })
                .await
                .map_err(|_| WriteRefusal::Stopped)?;
            rx.await.unwrap_or(Err(WriteRefusal::Stopped))
        })
    })
}

/// Runs `task` on `runtime`. The returned future yields its output (`None` if the runtime
/// dropped it), and dropping that future aborts the task, so an answer nobody waits for any
/// more is not worked on.
fn spawn_aborting<T: Send + 'static>(
    runtime: &tokio::runtime::Handle,
    task: impl Future<Output = T> + Send + 'static,
) -> impl Future<Output = Option<T>> + Send + 'static {
    let mut task = crate::exec::AbortOnDrop(runtime.spawn(task));
    async move { (&mut task.0).await.ok() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn start(dir: &std::path::Path) -> CoreHandle {
        CoreHandle::start(config(dir)).unwrap()
    }

    /// A core whose manager never runs, held so its queues stay open: what the handle does
    /// before a command is queued, with nothing the manager handles in between (it shares its
    /// own session choices and ends grants on each command it takes).
    fn stalled(dir: &std::path::Path) -> (CoreHandle, impl Future<Output = ()>) {
        CoreHandle::unstarted(config(dir)).unwrap()
    }

    fn config(dir: &std::path::Path) -> CoreConfig {
        CoreConfig {
            config_dir: dir.to_owned(),
            settings: Settings::default(),
            settings_error: None,
            kubeconfig_base: Vec::new(),
            home: None,
            watch_files: false,
            watch_timing: Default::default(),
        }
    }

    // #1306: a Stop of the sign-in queue and a Cancel hold from the click, with the manager not
    // there to handle them.
    #[test]
    fn a_stop_and_a_cancel_hold_before_they_are_queued() {
        use crate::connection::policy::CredentialAccess;
        use crate::credential::CredentialSource;
        let dir = tempfile::tempdir().unwrap();
        let (core, _manager) = stalled(dir.path());
        let starts = |access: &CredentialAccess| {
            let lease = access.grant(CredentialSource::Plugin).lease();
            lease.start_if_held(|| ()).is_some()
        };
        let run = || {
            let access = CredentialAccess::always();
            core.kept.admit_queue_run(1, &access);
            access
        };

        let running = run();
        core.send(Command::StopSignInQueue(2));
        assert!(starts(&running), "the Stop of another queue");
        let running = run();
        core.send(Command::StopSignInQueue(1));
        assert!(!starts(&running));
        assert!(!starts(&run()), "nor one started after the Stop");

        let click = CredentialAccess::clicked_for_tests("dev");
        core.kept.admit_member("dev", &click);
        core.send(Command::CancelSignIn("other".to_owned()));
        core.send(Command::CancelSignIn("dev".to_owned()));
        assert!(!starts(&click));
    }

    // #730: a flood of commands and requests loses nothing behind it. A settings change and a
    // write's gate check sent among them each arrive once, the settings change in the order sent.
    #[tokio::test]
    async fn a_flood_loses_no_settings_change_or_write_check() {
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = dir.path().join("kubeconfig");
        let mut contents = String::from(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    server: https://127.0.0.1:1\nusers:\n- name: u\n  user:\n    token: t\ncontexts:\n",
        );
        for name in ["one", "two"] {
            contents += &format!("- name: {name}\n  context:\n    cluster: c\n    user: u\n");
        }
        std::fs::write(&kubeconfig, contents).unwrap();
        let config = dir.path().join("config");
        let core = CoreHandle::start(CoreConfig {
            config_dir: config.clone(),
            settings: Settings::default(),
            settings_error: None,
            kubeconfig_base: vec![kubeconfig],
            home: None,
            watch_files: false,
            watch_timing: Default::default(),
        })
        .unwrap();
        let events = core.events();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(events.recv().await, Ok(Event::ClustersChanged(_))) {}
        })
        .await
        .expect("the kubeconfig loads");

        let flood = |core: &CoreHandle| {
            for _ in 0..20_000 {
                core.send(Command::CancelConnection {
                    cluster: "nowhere".into(),
                    generation: 0,
                });
                drop(core.keep_watching());
            }
        };
        // Refused with an error naming the cluster: a marker in the event order.
        let marker = |cluster: &str| Command::SetTrusted {
            cluster: cluster.into(),
            server: Some("https://elsewhere".into()),
            request: 0,
        };
        flood(&core);
        core.send(marker("one"));
        core.send(Command::SetAppearance(Appearance::Dark));
        let write = core.write_client("one", None, None);
        core.send(marker("two"));
        flood(&core);

        let answer = tokio::time::timeout(Duration::from_secs(30), write)
            .await
            .expect("the gate answers");
        // Answered by the gate (a protected, unconnected cluster), not lost with the core.
        assert!(
            matches!(&answer, Err(WriteRefusal::Protected { cluster }) if cluster == "one"),
            "{:?}",
            answer.map(|_| ())
        );

        let mut seen: Vec<String> = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            while !seen.iter().any(|e| e.contains("\"two\"")) {
                match events.recv().await.expect("the core runs") {
                    Event::Error(message) => seen.push(message),
                    Event::SettingsChanged { settings, .. }
                        if settings.appearance == Appearance::Dark =>
                    {
                        seen.push("dark".to_owned());
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("both markers arrive");
        let first = |want: &dyn Fn(&String) -> bool| seen.iter().position(want).unwrap();
        let one = first(&|e| e.contains("\"one\""));
        let dark = first(&|e| e == "dark");
        let two = first(&|e| e.contains("\"two\""));
        assert!(one < dark && dark < two, "{seen:?}");
        assert_eq!(seen.iter().filter(|e| e.contains("\"one\"")).count(), 1);
        assert_eq!(seen.iter().filter(|e| e.contains("\"two\"")).count(), 1);
        let on_disk = crate::settings::load_settings(&config).unwrap();
        assert_eq!(on_disk.appearance, Appearance::Dark);
    }

    // Quit returns only after waiting for a plugin still running, and no longer than its bound.
    #[tokio::test]
    async fn quitting_waits_for_a_running_plugin_within_its_bound() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let _running = core.kept.track_for_tests();
        let began = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(2), core.stop_keep_watching())
            .await
            .expect("the wait is bounded");
        assert!(began.elapsed() >= crate::manager::QUIT_WAIT);
    }

    // covers UP-138: keep watching turned off in a Settings save ends the cluster's grant before
    // the save is queued, as the overview's toggle does, whether or not the save is written.
    #[tokio::test]
    async fn keep_watching_off_in_a_settings_save_ends_its_grant_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let revocations = core.kept.revocations("dev");
        let others = core.kept.revocations("other");
        let save = core.write_settings(vec![crate::settings::SettingsWrite::KeepWatching {
            context: "dev".into(),
            on: None,
        }]);
        assert_eq!(
            core.kept.revocations("dev"),
            revocations + 1,
            "ended before the save is answered"
        );
        assert_eq!(core.kept.revocations("other"), others);
        let _ = save.await;
    }

    // A disconnect of a cluster its saved choice alone keeps watching leaves its grant. Any other
    // cluster's ends at once, and so does one with a choice for the session still queued.
    #[tokio::test]
    async fn a_disconnect_ends_the_grant_unless_the_saved_choice_keeps_it_watched() {
        use crate::keep_watching::SessionKeepWatching;
        let dir = tempfile::tempdir().unwrap();
        let (core, _manager) = stalled(dir.path());
        let disconnect = |saved: bool| {
            let saved: std::collections::HashSet<_> =
                saved.then(|| "dev".to_owned()).into_iter().collect();
            core.kept
                .set_session_choices(Default::default(), Default::default(), saved);
            let revocations = core.kept.revocations("dev");
            core.send(Command::DisconnectCluster("dev".into()));
            core.kept.revocations("dev") != revocations
        };
        assert!(!disconnect(true), "kept by its saved choice");
        assert!(disconnect(false), "not kept");

        core.send(Command::SetSessionKeepWatching {
            cluster: "dev".into(),
            choice: SessionKeepWatching::Off { route: None },
        });
        let saved = std::iter::once("dev".to_owned()).collect();
        core.kept
            .set_session_choices(Default::default(), Default::default(), saved);
        let revocations = core.kept.revocations("dev");
        core.send(Command::DisconnectCluster("dev".into()));
        assert_eq!(
            core.kept.revocations("dev"),
            revocations + 1,
            "a choice for the session still queued"
        );
    }

    // covers UP-139: every Off for keep watching for the session ends the cluster's grant before
    // the command is queued: off for the session, the saved choice off while the session keeps
    // it on, and Use saved setting while it is on for the session alone. Use saved setting over
    // a saved on ends nothing. An approval sent carries the revocations counted then.
    #[tokio::test]
    async fn every_session_off_ends_the_grant_before_it_is_queued() {
        use crate::keep_watching::SessionKeepWatching;
        let dir = tempfile::tempdir().unwrap();
        let (core, _manager) = stalled(dir.path());
        let sent = |command: Command, session_only: bool| {
            let ids: std::collections::HashSet<_> =
                session_only.then(|| "dev".to_owned()).into_iter().collect();
            core.kept
                .set_session_choices(ids.clone(), ids, Default::default());
            let revocations = core.kept.revocations("dev");
            // Ended before it is queued: counted as soon as it is sent.
            core.send(command);
            core.kept.revocations("dev") != revocations
        };
        let use_saved = || Command::SetSessionKeepWatching {
            cluster: "dev".into(),
            choice: SessionKeepWatching::UseSaved,
        };
        assert!(sent(use_saved(), true), "on for the session alone");
        assert!(!sent(use_saved(), false), "saved on too, it stays watched");
        let off = Command::SetSessionKeepWatching {
            cluster: "dev".into(),
            choice: SessionKeepWatching::Off { route: None },
        };
        assert!(sent(off, false), "off for the session");
        let saved_off = Command::SetKeepWatching {
            cluster: "dev".into(),
            definition: None,
        };
        assert!(sent(saved_off, true), "the saved choice off");
    }

    #[tokio::test]
    async fn a_subscription_resolves_at_once_and_releases_its_hub_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let mut sub = core.subscribe("nowhere", &KindId::pods());
        assert_eq!(sub.cluster(), "nowhere");
        tokio::time::timeout(Duration::from_secs(5), sub.changed())
            .await
            .expect("the first change resolves at once");
        assert_eq!(sub.latest().state, SyncState::Idle);
        assert_eq!(core.sync_states("nowhere").len(), 1);
        drop(sub);
        // The manager releases the hub once it hears about the drop.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !core.sync_states("nowhere").is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("hub released");
    }

    // covers UP-31: the stores are read through the hubs alone (`HubRegistry::stored`), which
    // hold no channel to the manager, so no watch can start.
    #[tokio::test]
    async fn stored_snapshots_read_without_subscribing() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        assert!(core.stored_snapshots("nowhere").await.is_empty());
        let _kept = core.store_for_tests(KindSnapshot {
            cluster: "nowhere".into(),
            kind: KindId::pods(),
            state: SyncState::Synced,
            ..Default::default()
        });
        let stored = core.stored_snapshots("nowhere").await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].kind, KindId::pods());
    }

    #[tokio::test]
    async fn requests_for_an_unknown_cluster_answer_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let err = core
            .fetch_object("nowhere", &KindId::pods(), Some("ns"), "p")
            .await
            .unwrap_err();
        assert!(err.contains("not connected"), "{err}");
        assert!(core.discovery("nowhere").await.is_none());
        assert!(core.watched_kinds("nowhere").await.is_empty());
    }

    // covers UP-44: opening or restarting a shell is a retry: it ends the rest of the cluster's
    // exec auth plugin, as Retry does.
    #[tokio::test]
    async fn a_shell_ends_the_rest_of_its_clusters_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let before = crate::auth_plugin::retry_epoch("shell-rest");
        let _session = core.exec(crate::exec::ExecRequest::shell("shell-rest", "ns", "p"));
        assert_eq!(crate::auth_plugin::retry_epoch("shell-rest"), before + 1);
    }

    // covers UP-47: a pod list nobody waits for any more stops: dropping the future aborts
    // the task doing the request.
    #[tokio::test]
    async fn dropping_a_spawned_request_aborts_it() {
        struct Flag(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Flag {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let (dropped, aborted) = tokio::sync::oneshot::channel();
        let flag = Flag(Some(dropped));
        let waiting = spawn_aborting(&tokio::runtime::Handle::current(), async move {
            let _flag = flag;
            std::future::pending::<()>().await;
        });
        // Not even polled once.
        drop(waiting);
        tokio::time::timeout(Duration::from_secs(5), aborted)
            .await
            .expect("the task was aborted, dropping what it held")
            .unwrap();

        let answered = spawn_aborting(&tokio::runtime::Handle::current(), async { 7 });
        assert_eq!(answered.await, Some(7));
    }

    #[tokio::test]
    async fn workload_pods_on_an_unknown_cluster_answer_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let err = core
            .workload_pods(
                "nowhere",
                "ns",
                PodSet::Selector("app=web".into()),
                Freshness::Current,
            )
            .await
            .unwrap_err();
        assert!(err.contains("not connected"), "{err}");
    }

    // covers UP-40
    #[tokio::test]
    async fn a_log_session_on_an_unknown_cluster_ends_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let target = LogTarget {
            namespace: "ns".into(),
            pod: "p".into(),
            container: None,
        };
        let mut session = core.open_logs("nowhere", target.clone(), LogOptions::default());
        assert_eq!(session.cluster(), "nowhere");
        assert_eq!(session.target(), Some(&target));
        assert_eq!(session.subject(), &LogSubject::Pod(target.clone()));
        assert!(session.options().follow);
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert!(session.changed().await, "core running");
                let snapshot = session.latest();
                if let crate::logs::LogState::Ended { error, .. } = &snapshot.state {
                    return error.clone();
                }
            }
        })
        .await
        .expect("the session ended");
        assert!(ended.unwrap().contains("nowhere"));
        session.set_paused(true);
        assert!(session.is_paused());
        // An ended session still answers, until it is dropped.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !session.latest().paused {
                assert!(session.changed().await);
            }
        })
        .await
        .expect("pause shown");
    }

    // covers UP-42: a view waits on a second reader while it keeps (and later drops) the session.
    #[tokio::test]
    async fn a_second_reader_follows_the_session_until_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let target = LogTarget {
            namespace: "ns".into(),
            pod: "p".into(),
            container: None,
        };
        let session = core.open_logs("nowhere", target, LogOptions::default());
        let mut updates = session.updates();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert!(updates.changed().await, "session open");
                if matches!(updates.latest().state, crate::logs::LogState::Ended { .. }) {
                    break;
                }
            }
        })
        .await
        .expect("the reader sees the session end");
        session.set_paused(true);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !updates.latest().paused {
                assert!(updates.changed().await);
            }
        })
        .await
        .expect("the reader sees the pause");
        drop(session);
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            while updates.changed().await {}
        })
        .await;
        assert!(
            closed.is_ok(),
            "the reader ends once the session is dropped"
        );
    }

    #[tokio::test]
    async fn search_logs_runs_off_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let mut buffer = crate::logs::LogBuffer::new(10);
        buffer.push(crate::logs::LogLine::parse("needle", false));
        buffer.push(crate::logs::LogLine::parse("hay", false));
        let search = core
            .search_logs(
                LogSearch::new(crate::logs::SearchQuery::new("NEEDLE")),
                buffer.view(),
            )
            .await;
        assert_eq!(search.matches(), &[0]);
    }

    // covers UP-41
    #[tokio::test]
    async fn exec_on_a_cluster_that_is_not_connected_fails_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let mut session = core.exec(ExecRequest::shell("nowhere", "ns", "pod"));
        let state = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = session.latest().state.clone();
                if state.is_finished() {
                    return state;
                }
                assert!(session.changed().await);
            }
        })
        .await
        .expect("fails at once");
        assert_eq!(
            state,
            crate::exec::ExecState::Failed(crate::exec::ExecFailure::new(
                crate::exec::ExecFailureKind::Unreachable,
                "\"nowhere\" is not connected"
            ))
        );
    }

    #[tokio::test]
    async fn compute_view_runs_off_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let core = start(dir.path());
        let rows = core
            .compute_view(Arc::new(KindSnapshot::default()), ViewQuery::default())
            .await;
        assert!(rows.is_empty());
    }
}
