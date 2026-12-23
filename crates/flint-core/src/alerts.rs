//! Decides which alerts to raise from successive problem snapshots of each cluster.
//!
//! The engine sends nothing and has no clock or I/O: a caller passes each cluster's
//! [`ClusterSnapshot`] with the current time to [`AlertEngine::observe`] and delivers the
//! [`AlertEvent`]s it returns.
//!
//! # Grouping
//!
//! Alerts are per [`AlertKey`]: a kind of problem on one workload. A rollout's replacement pods
//! have new UIDs but the same owner, so they stay one alert. An object with no usable owner is
//! its own group, keyed by name, so a recreated object continues the same alert. Karpenter
//! NodeClaims stuck on the way in are one alert per NodePool that launched them.
//!
//! # Life of an alert
//!
//! - A new group raises once, and stays open silently while it is seen.
//! - A group that disappears is held for [`AlertConfig::cooldown`]. If it returns in that time
//!   nothing is sent, so a crash loop's short healthy runs do not re-alert. Otherwise it
//!   resolves, and only a group that raised its own alert reports that.
//! - Missing data never resolves anything. While a cluster or a kind of problem cannot be
//!   checked, its groups are [`OpenAlertState::Unknown`], and the cooldown restarts once it can.
//! - The first check of each kind of problem is a baseline and raises nothing, unless
//!   [`AlertConfig::alert_on_existing`] is set.
//! - Availability changes are rate-limited: a cluster reports unavailable at most once per
//!   [`AlertConfig::burst_window`], all clusters share [`AlertConfig::burst_limit`] changes per
//!   window. The first readable pass reports recovery. Kept feeds report partial passes via
//!   [`AlertEngine::observe_coverage_loss`] until the next full check.
//! - A cluster that has never been read starts no outage, unless the caller expects it to be
//!   readable ([`AlertEngine::observe_expected_unavailable`]), as for one kept watching.
//!
//! # Hold-down
//!
//! A problem with a [`Problem::hold_down`] has no time in its status, so it may simply still be
//! starting. It takes part in alerting only once its id has been present for that long.
//!
//! - One that clears first raises and resolves nothing, and its wait restarts if it returns.
//! - A pass that cannot check its kind, or an unavailable cluster, leaves the wait running.
//! - A group already open is not held back, including one in its cooldown.
//! - A problem at the first check of its kind is baseline at once, so it never raises later.
//!
//! # Partly checked kinds
//!
//! A kind in [`ClusterSnapshot::Available::partial`] is one whose problems found are certain,
//! though others may be missing, such as a KEDA ScaledObject's own failure while its HPA cannot
//! be read. Its problems raise and update alerts as usual. A group of it not seen is
//! [`OpenAlertState::Unknown`] instead of clearing, so nothing of it resolves.
//!
//! A first check that is partial is a baseline for what it found, and the first full check after
//! it is a baseline for what only that one could see: a ScaledObject at its maximum all along,
//! shown once its HPA is read, does not raise as new.
//!
//! # Unknown owners
//!
//! A pod names only its ReplicaSet, which changes on each rollout, so its alert group is known
//! only once the ReplicaSet has been read. A problem whose owner is not known
//! ([`Problem::owner_known`] is false) is left out of the pass, and since it may belong to any
//! workload in its namespace, the groups of its kind there that are not seen are
//! [`OpenAlertState::Unknown`]: they neither clear nor resolve. Owners are never guessed from
//! names. Everything else of the kind raises and resolves as usual, so one pod of unknown owner
//! does not silence a new crash loop elsewhere.
//!
//! Once its owner is known, the problem joins its group: one still open is open again without an
//! event, one no longer tracked raises, and one not seen any more starts a full cooldown.
//!
//! A kind that has not had its first check yet waits for every owner: the whole kind is
//! unchecked in a pass with a problem of unknown owner, so the baseline is never taken without
//! one. A pass with no problem of a kind has nothing of unknown owner, so it still counts as a
//! check of that kind.
//!
//! # Text
//!
//! [`AlertEvent::text`] is Flint's wording plus counts. It holds no object names and no
//! server-supplied message. Names are in typed fields, for the front end to display safely.

// module-tests: alerts_tests.rs

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use k8s_openapi::jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

mod hidden;
mod outage;

pub use hidden::HiddenChange;
pub use outage::OutageChange;

use crate::external_secrets::EsKind;
use crate::problems::{
    ExternalSecretsIssue, HelmIssue, Problem, ProblemId, ProblemKind, ProblemOwner,
    ProblemSeverity, ProblemSubject, Scaler, ScalingIssue, WorkloadKind,
};

/// How long a group must stay absent before it resolves and can raise again.
///
/// Longer than the kubelet's five-minute maximum restart back-off, so a crash loop at full
/// back-off cannot clear between two restarts.
pub const DEFAULT_COOLDOWN: SignedDuration = SignedDuration::from_secs(10 * 60);

/// How many raised, and separately resolved, alerts a cluster sends per window.
pub const DEFAULT_BURST_LIMIT: u32 = 5;

/// The length of the rate-limit window.
pub const DEFAULT_BURST_WINDOW: SignedDuration = SignedDuration::from_secs(5 * 60);

/// How long a cluster must stay unavailable before that is reported.
pub const DEFAULT_UNAVAILABLE_AFTER: SignedDuration = SignedDuration::from_secs(2 * 60);

/// The most clusters the engine tracks.
pub const MAX_CLUSTERS: usize = 256;

/// The most groups tracked per cluster. Further ones are counted in a summary.
pub const MAX_TRACKED_PER_CLUSTER: usize = 512;

/// How many of the tracked slots only critical groups can take, so that long-lived warnings
/// cannot crowd out a new critical problem.
pub const CRITICAL_RESERVED_PER_CLUSTER: usize = 64;

/// The longest name kept in a key: the Kubernetes limit for a DNS subdomain name.
pub const MAX_NAME_BYTES: usize = 253;

/// Every kind of problem, for tracking which have had their first check.
const ALL_KINDS: [ProblemKind; ProblemKind::ALL.len()] = ProblemKind::ALL;

/// Tuning for an [`AlertEngine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlertConfig {
    /// See [`DEFAULT_COOLDOWN`].
    pub cooldown: SignedDuration,
    /// See [`DEFAULT_BURST_LIMIT`].
    pub burst_limit: u32,
    /// See [`DEFAULT_BURST_WINDOW`].
    pub burst_window: SignedDuration,
    /// See [`DEFAULT_UNAVAILABLE_AFTER`].
    pub unavailable_after: SignedDuration,
    /// How long a kept cluster can go without a full check.
    pub coverage_loss_after: SignedDuration,
    /// Raise problems that already exist at the first check, instead of taking them as baseline.
    pub alert_on_existing: bool,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            cooldown: DEFAULT_COOLDOWN,
            burst_limit: DEFAULT_BURST_LIMIT,
            burst_window: DEFAULT_BURST_WINDOW,
            unavailable_after: DEFAULT_UNAVAILABLE_AFTER,
            coverage_loss_after: SignedDuration::from_secs(10 * 60),
            alert_on_existing: false,
        }
    }
}

/// What an alert is about.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AlertSubject {
    /// Everything under one controller.
    Workload {
        namespace: String,
        owner: ProblemOwner,
    },
    /// A pod with no usable owner.
    Pod { namespace: String, name: String },
    /// A Job with no usable owner.
    Job { namespace: String, name: String },
    /// A node.
    Node { name: String },
    /// An autoscaler. `namespace` is empty for a cluster-scoped one.
    Scaler {
        scaler: Scaler,
        namespace: String,
        name: String,
    },
    ExternalSecrets {
        kind: EsKind,
        namespace: Option<String>,
        name: String,
    },
    GitOps {
        kind: crate::problems::GitOpsKind,
        namespace: String,
        name: String,
    },
    /// A Helm release.
    HelmRelease { namespace: String, name: String },
}

impl AlertSubject {
    pub(crate) fn is_bounded(&self) -> bool {
        self.borrowed().is_bounded()
    }

    fn borrowed(&self) -> SubjectRef<'_> {
        match self {
            Self::Workload { namespace, owner } => SubjectRef::owned_by(namespace, owner),
            Self::Pod { namespace, name } => SubjectRef::Pod { namespace, name },
            Self::Job { namespace, name } => SubjectRef::Job { namespace, name },
            Self::Node { name } => SubjectRef::Node { name },
            Self::Scaler {
                scaler,
                namespace,
                name,
            } => SubjectRef::Scaler {
                scaler: *scaler,
                namespace,
                name,
            },
            Self::ExternalSecrets {
                kind,
                namespace,
                name,
            } => SubjectRef::ExternalSecrets {
                kind: *kind,
                namespace: namespace.as_deref(),
                name,
            },
            Self::GitOps {
                kind,
                namespace,
                name,
            } => SubjectRef::GitOps {
                kind: *kind,
                namespace,
                name,
            },
            Self::HelmRelease { namespace, name } => SubjectRef::HelmRelease { namespace, name },
        }
    }
}

/// An [`AlertSubject`] that borrows its names, so a pass can group thousands of problems without
/// copying one. It has the variants and fields of [`AlertSubject`] in the same order, so both
/// sort alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum SubjectRef<'a> {
    Workload {
        namespace: &'a str,
        group: &'a str,
        kind: &'a str,
        name: &'a str,
    },
    Pod {
        namespace: &'a str,
        name: &'a str,
    },
    Job {
        namespace: &'a str,
        name: &'a str,
    },
    Node {
        name: &'a str,
    },
    Scaler {
        scaler: Scaler,
        namespace: &'a str,
        name: &'a str,
    },
    ExternalSecrets {
        kind: EsKind,
        namespace: Option<&'a str>,
        name: &'a str,
    },
    GitOps {
        kind: crate::problems::GitOpsKind,
        namespace: &'a str,
        name: &'a str,
    },
    HelmRelease {
        namespace: &'a str,
        name: &'a str,
    },
}

impl<'a> SubjectRef<'a> {
    fn owned_by(namespace: &'a str, owner: &'a ProblemOwner) -> Self {
        Self::Workload {
            namespace,
            group: &owner.group,
            kind: &owner.kind,
            name: &owner.name,
        }
    }

    /// What an alert about `subject`, under `owner` when it has one, is about.
    fn of(subject: &'a ProblemSubject, owner: Option<&'a ProblemOwner>) -> Self {
        match (subject, owner) {
            (ProblemSubject::Node { name, .. }, _) => Self::Node { name },
            (ProblemSubject::ExternalSecrets(subject), _) => Self::ExternalSecrets {
                kind: subject.kind,
                namespace: subject.namespace.as_deref(),
                name: &subject.name,
            },
            (
                ProblemSubject::GitOps {
                    kind,
                    namespace,
                    name,
                    ..
                },
                _,
            ) => Self::GitOps {
                kind: *kind,
                namespace,
                name,
            },
            (ProblemSubject::HelmRelease { namespace, name }, _) => {
                Self::HelmRelease { namespace, name }
            }
            // Each NodeClaim is one node: many stuck at once are one NodePool's trouble.
            (
                ProblemSubject::Scaler {
                    scaler: Scaler::NodeClaim,
                    ..
                },
                Some(pool),
            ) => Self::Scaler {
                scaler: Scaler::NodePool,
                namespace: "",
                name: &pool.name,
            },
            (
                ProblemSubject::Scaler {
                    scaler,
                    namespace,
                    name,
                    ..
                },
                _,
            ) => Self::Scaler {
                scaler: *scaler,
                namespace,
                name,
            },
            (
                ProblemSubject::Container { namespace, .. }
                | ProblemSubject::Pod { namespace, .. }
                | ProblemSubject::Job { namespace, .. },
                Some(owner),
            ) => Self::owned_by(namespace, owner),
            (
                ProblemSubject::Workload {
                    kind,
                    namespace,
                    name,
                    ..
                },
                _,
            ) => Self::Workload {
                namespace,
                group: WorkloadKind::GROUP,
                kind: kind.name(),
                name,
            },
            (ProblemSubject::Container { namespace, pod, .. }, None) => Self::Pod {
                namespace,
                name: pod,
            },
            (
                ProblemSubject::Pod {
                    namespace, name, ..
                },
                None,
            ) => Self::Pod { namespace, name },
            (
                ProblemSubject::Job {
                    namespace, name, ..
                },
                None,
            ) => Self::Job { namespace, name },
        }
    }

    fn is_bounded(self) -> bool {
        let fits = |part: &str| part.len() <= MAX_NAME_BYTES;
        match self {
            Self::Workload {
                namespace,
                group,
                kind,
                name,
            } => [namespace, group, kind, name].into_iter().all(fits),
            Self::Pod { namespace, name }
            | Self::Job { namespace, name }
            | Self::GitOps {
                namespace, name, ..
            }
            | Self::HelmRelease { namespace, name }
            | Self::Scaler {
                namespace, name, ..
            } => fits(namespace) && fits(name),
            Self::Node { name } => fits(name),
            Self::ExternalSecrets {
                namespace, name, ..
            } => fits(name) && namespace.is_none_or(fits),
        }
    }

    fn to_subject(self) -> AlertSubject {
        match self {
            Self::Workload {
                namespace,
                group,
                kind,
                name,
            } => AlertSubject::Workload {
                namespace: namespace.to_owned(),
                owner: ProblemOwner {
                    group: group.to_owned(),
                    kind: kind.to_owned(),
                    name: name.to_owned(),
                },
            },
            Self::Pod { namespace, name } => AlertSubject::Pod {
                namespace: namespace.to_owned(),
                name: name.to_owned(),
            },
            Self::Job { namespace, name } => AlertSubject::Job {
                namespace: namespace.to_owned(),
                name: name.to_owned(),
            },
            Self::Node { name } => AlertSubject::Node {
                name: name.to_owned(),
            },
            Self::Scaler {
                scaler,
                namespace,
                name,
            } => AlertSubject::Scaler {
                scaler,
                namespace: namespace.to_owned(),
                name: name.to_owned(),
            },
            Self::ExternalSecrets {
                kind,
                namespace,
                name,
            } => AlertSubject::ExternalSecrets {
                kind,
                namespace: namespace.map(str::to_owned),
                name: name.to_owned(),
            },
            Self::GitOps {
                kind,
                namespace,
                name,
            } => AlertSubject::GitOps {
                kind,
                namespace: namespace.to_owned(),
                name: name.to_owned(),
            },
            Self::HelmRelease { namespace, name } => AlertSubject::HelmRelease {
                namespace: namespace.to_owned(),
                name: name.to_owned(),
            },
        }
    }
}

/// The identity of an alert within a cluster.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AlertKey {
    pub kind: ProblemKind,
    pub subject: AlertSubject,
}

/// An [`AlertKey`] that borrows its names: what a pass groups problems by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct KeyRef<'a> {
    kind: ProblemKind,
    subject: SubjectRef<'a>,
}

impl<'a> KeyRef<'a> {
    fn of(kind: ProblemKind, subject: &'a ProblemSubject, owner: Option<&'a ProblemOwner>) -> Self {
        Self {
            kind: alert_kind(kind),
            subject: SubjectRef::of(subject, owner),
        }
    }

    /// The alert group of a problem. A workload's own problem is keyed by the workload itself.
    fn of_problem(problem: &'a Problem) -> Self {
        Self::of(problem.kind(), &problem.id.subject, problem.owner.as_ref())
    }

    fn to_key(self) -> AlertKey {
        AlertKey {
            kind: self.kind,
            subject: self.subject.to_subject(),
        }
    }
}

/// The alert group of a problem, as an owned key.
pub(crate) fn key_of(problem: &Problem) -> AlertKey {
    KeyRef::of_problem(problem).to_key()
}

/// The kind an alert is keyed by. A ScaledObject's two issues are one alert: its own failure and
/// its HPA's limit can take turns while the object stays in trouble, and a switch is not news.
/// A NodePool's are too, for the same reason, and so are a Helm release's: one stuck pending
/// that then fails is the same trouble. Both kinds are always checked together, so the one
/// standing for them is unchecked with them.
pub fn alert_kind(kind: ProblemKind) -> ProblemKind {
    match kind {
        ProblemKind::Scaling(scaler @ (Scaler::Keda | Scaler::NodePool), _) => {
            ProblemKind::Scaling(scaler, ScalingIssue::CannotScale)
        }
        ProblemKind::ExternalSecrets(EsKind::ClusterExternalSecret, _) => {
            ProblemKind::ExternalSecrets(
                EsKind::ClusterExternalSecret,
                ExternalSecretsIssue::SyncFailed,
            )
        }
        ProblemKind::HelmRelease(_) => ProblemKind::HelmRelease(HelmIssue::Failed),
        other => other,
    }
}

impl AlertKey {
    /// The alert a problem of `kind` about `subject`, under `owner` when its owner is known,
    /// raises: what a problem list row names, so its row can find its alert.
    pub fn of(kind: ProblemKind, subject: &ProblemSubject, owner: Option<&ProblemOwner>) -> Self {
        KeyRef::of(kind, subject, owner).to_key()
    }

    fn borrowed(&self) -> KeyRef<'_> {
        KeyRef {
            kind: self.kind,
            subject: self.subject.borrowed(),
        }
    }

    /// The alert of an ExternalSecret's missing target Secret.
    pub fn external_secret_target(subject: &crate::external_secrets::Subject) -> Self {
        Self {
            kind: ProblemKind::ExternalSecrets(
                EsKind::ExternalSecret,
                ExternalSecretsIssue::TargetMissing,
            ),
            subject: AlertSubject::ExternalSecrets {
                kind: subject.kind,
                namespace: subject.namespace.clone(),
                name: subject.name.clone(),
            },
        }
    }
}

fn groups_external_secrets(kind: ProblemKind) -> bool {
    matches!(
        kind,
        ProblemKind::ExternalSecrets(
            EsKind::SecretStore | EsKind::ClusterSecretStore | EsKind::ClusterExternalSecret,
            _
        )
    )
}

/// One pass over a cluster.
#[derive(Clone, Copy, Debug)]
pub enum ClusterSnapshot<'a> {
    /// The cluster was read. Problems of an `unchecked` kind could not be determined, so what is
    /// known about them is kept as unknown.
    Available {
        problems: &'a [Problem],
        unchecked: &'a [ProblemKind],
        /// Alerts of a checked kind that this pass could not judge: any standing for them is
        /// kept as unknown, and nothing raises for them.
        unverified: &'a [AlertKey],
        /// Of the `unchecked` kinds, those whose problems listed are certain, though others may
        /// be missing: see [partly checked kinds](self#partly-checked-kinds). The two issues of a
        /// ScaledObject or of a NodePool are one alert, so they are listed together.
        partial: &'a [ProblemKind],
        /// Current problems a suppression hides: followed like the others, and never told.
        hidden: &'a [Problem],
    },
    /// The cluster could not be read.
    Unavailable,
}

impl<'a> ClusterSnapshot<'a> {
    /// A snapshot in which every kind of problem was checked.
    pub fn complete(problems: &'a [Problem]) -> Self {
        Self::Available {
            problems,
            unchecked: &[],
            unverified: &[],
            partial: &[],
            hidden: &[],
        }
    }
}

/// One alert to raise or resolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    pub cluster: Arc<str>,
    pub key: AlertKey,
    /// How many problems the group held, or how many ExternalSecrets failed behind it.
    pub affected: u32,
    /// Flint's description, from [`Problem::summary`].
    pub summary: &'static str,
}

impl Alert {
    /// How urgent the alert is.
    pub fn severity(&self) -> ProblemSeverity {
        self.key.kind.severity()
    }
}

/// Alerts held back by the rate limit or capacity, reported together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertSummary {
    pub cluster: Arc<str>,
    /// New problem groups not alerted on individually.
    pub new: u32,
    /// Resolved groups not reported individually.
    pub resolved: u32,
    /// Problem groups beyond what the engine can track.
    pub untracked: u32,
    /// The most urgent of the `new` groups and of the `untracked` groups with a known kind.
    pub highest: Option<ProblemSeverity>,
}

/// Alerts of several clusters held back by the app-wide budget, reported together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetSummary {
    /// The first of the clusters by name, which opening the notification shows.
    pub first: Arc<str>,
    /// How many clusters it covers, always more than one.
    pub clusters: u32,
    pub new: u32,
    pub resolved: u32,
    pub untracked: u32,
    pub highest: Option<ProblemSeverity>,
}

/// Only fixed wording leaves Flint in notifications, incident history and webhooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CoverageLoss {
    SignIn,
    Unreachable,
    Forbidden,
    Incomplete,
    /// Its context left the kubeconfig files.
    NotInKubeconfig,
    /// Its context points at another server or proxy than the one it is kept watching on.
    Moved,
}

impl CoverageLoss {
    fn message(self) -> &'static str {
        match self {
            Self::SignIn => "Sign-in expired or required. Open the cluster to sign in again.",
            Self::Unreachable => "Cluster unreachable. Check the network or VPN and reconnect.",
            Self::Forbidden => "Permission denied. Restore list and watch access.",
            Self::Incomplete => {
                "Checks incomplete. Open the cluster overview to review failed checks."
            }
            Self::NotInKubeconfig => {
                "No longer in kubeconfig, so it is not watched. Restore its context or stop \
                 watching it on Home."
            }
            Self::Moved => {
                "Its server or proxy changed, so it is not watched. Turn Keep Watching off and on \
                 again to watch it there."
            }
        }
    }
}

/// What a caller should deliver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlertEvent {
    /// A new problem group.
    Raised(Alert),
    /// A raised group has stayed clear for the cooldown.
    Resolved(Alert),
    /// Several alerts in one message.
    Summary(AlertSummary),
    /// Several alerts of several clusters in one message.
    FleetSummary(FleetSummary),
    /// The cluster has stayed unavailable; `open` groups are now unknown.
    ClusterUnavailable {
        cluster: Arc<str>,
        open: u32,
        reason: Option<CoverageLoss>,
    },
    /// A cluster reported as unavailable can be read again.
    ClusterAvailable { cluster: Arc<str> },
}

impl AlertEvent {
    /// Flint's wording for this event. Never contains names or server-supplied text.
    pub fn text(&self) -> String {
        match self {
            Self::Raised(alert)
                if alert.affected > 1
                    || (groups_external_secrets(alert.key.kind) && alert.affected > 0) =>
            {
                format!("{} ({} affected)", alert.summary, alert.affected)
            }
            Self::Raised(alert) => alert.summary.to_owned(),
            Self::Resolved(alert) => resolved_text(alert.key.kind).to_owned(),
            Self::Summary(summary) => {
                summary_text(summary.new, summary.resolved, summary.untracked)
            }
            Self::FleetSummary(summary) => format!(
                "{} across {} clusters",
                summary_text(summary.new, summary.resolved, summary.untracked),
                summary.clusters
            ),
            Self::ClusterUnavailable {
                reason: Some(reason),
                ..
            } => reason.message().into(),
            Self::ClusterUnavailable { open: 0, .. } => "Cluster can no longer be checked".into(),
            Self::ClusterUnavailable { open, .. } => format!(
                "Cluster can no longer be checked; {} now unknown",
                counted(*open, "open problem")
            ),
            Self::ClusterAvailable { .. } => "Cluster can be checked again".to_owned(),
        }
    }
}

fn resolved_text(kind: ProblemKind) -> &'static str {
    match kind {
        ProblemKind::CrashLoop => "Crash loop no longer reported",
        ProblemKind::OomKilled => "Out-of-memory kill no longer reported",
        ProblemKind::NodeNotReady => "Node no longer reported as not ready",
        ProblemKind::JobFailed => "Job failure no longer reported",
        ProblemKind::ImagePull => "Image pull failure no longer reported",
        ProblemKind::WorkloadShort => "Missing replicas no longer reported",
        ProblemKind::PodPending => "Pod no longer reported as stuck Pending",
        ProblemKind::ExternalSecrets(..) => "External Secrets problem no longer reported",
        ProblemKind::GitOps(..) => "GitOps problem no longer reported",
        // Keyed by one kind for both of its issues: see `alert_kind`.
        ProblemKind::HelmRelease(_) => "Helm release no longer reported as failed or stuck",
        // Keyed by one kind for both of its issues: see `alert_kind`.
        ProblemKind::Scaling(Scaler::Keda, _) => {
            "ScaledObject no longer reported as unable to scale or at its maximum"
        }
        // Keyed by one kind for both of its issues: see `alert_kind`.
        ProblemKind::Scaling(Scaler::NodePool, _) => {
            "NodePool no longer reported as unable to launch nodes or at a resource limit"
        }
        ProblemKind::Scaling(Scaler::NodeClaim, _) => {
            "NodePool's NodeClaims no longer reported as stuck"
        }
        ProblemKind::Scaling(_, ScalingIssue::CannotScale) => {
            "Autoscaler no longer reported as unable to scale"
        }
        ProblemKind::Scaling(_, ScalingIssue::AtMaximum) => {
            "Autoscaler no longer reported at its maximum"
        }
    }
}

fn summary_text(new: u32, resolved: u32, untracked: u32) -> String {
    let parts = [
        (new, "new problem"),
        (resolved, "resolved problem"),
        (untracked, "further problem"),
    ];
    let parts: Vec<String> = parts
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, noun)| counted(count, noun))
        .collect();
    parts.join(", ")
}

fn counted(count: u32, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

/// Whether a tracked group is known to be happening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenAlertState {
    /// Seen in the latest check, or absent for less than the cooldown.
    Open,
    /// Its cluster or kind of problem cannot be checked right now.
    Unknown,
}

/// A tracked group, for a front end to list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenAlert {
    pub key: AlertKey,
    pub state: OpenAlertState,
    pub affected: u32,
}

/// [`AlertEngine::observe`] was given a new cluster while at [`MAX_CLUSTERS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClusterLimitReached;

impl fmt::Display for ClusterLimitReached {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "alerts track at most {MAX_CLUSTERS} clusters")
    }
}

impl std::error::Error for ClusterLimitReached {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Open,
    Clearing { since: Timestamp },
    Unknown,
}

#[derive(Clone, Copy, Debug)]
struct Tracked {
    status: Status,
    /// Whether this group raised its own alert, and so reports its own resolution.
    raised: bool,
    /// A suppression hides all of it: see [`hidden`].
    hidden: bool,
    affected: u32,
    summary: &'static str,
}

impl Tracked {
    /// Whether the group has been clear for the whole cooldown.
    fn cooldown_over(&self, now: Timestamp, cooldown: SignedDuration) -> bool {
        matches!(self.status, Status::Clearing { since } if now.duration_since(since) >= cooldown)
    }
}

#[derive(Clone, Debug)]
struct RateWindow {
    start: Timestamp,
    raised: u32,
    resolved: u32,
    summary_sent: bool,
    pending_new: u32,
    pending_resolved: u32,
    pending_untracked: u32,
    pending_highest: Option<ProblemSeverity>,
}

impl RateWindow {
    fn new(now: Timestamp) -> Self {
        Self {
            start: now,
            raised: 0,
            resolved: 0,
            summary_sent: false,
            pending_new: 0,
            pending_resolved: 0,
            pending_untracked: 0,
            pending_highest: None,
        }
    }

    fn roll(&mut self, now: Timestamp, length: SignedDuration) {
        if now.duration_since(self.start) >= length {
            self.start = now;
            self.raised = 0;
            self.resolved = 0;
            self.summary_sent = false;
        }
    }

    /// Forgets what was waiting for a summary, so none is sent for changes counted before.
    fn drop_pending(&mut self) {
        self.pending_new = 0;
        self.pending_resolved = 0;
        self.pending_untracked = 0;
        self.pending_highest = None;
    }

    /// The pending summary, at most one per window.
    fn take_summary(&mut self, cluster: &Arc<str>) -> Option<AlertEvent> {
        let pending = self.pending_new + self.pending_resolved + self.pending_untracked;
        if pending == 0 || self.summary_sent {
            return None;
        }
        self.summary_sent = true;
        Some(AlertEvent::Summary(AlertSummary {
            cluster: Arc::clone(cluster),
            new: std::mem::take(&mut self.pending_new),
            resolved: std::mem::take(&mut self.pending_resolved),
            untracked: std::mem::take(&mut self.pending_untracked),
            highest: self.pending_highest.take(),
        }))
    }
}

/// Its large maps share their keys with a copy, so copying it costs no allocation per entry.
#[derive(Clone, Debug)]
struct ClusterState {
    tracked: HashMap<Arc<AlertKey>, Tracked>,
    /// The groups that recovered with no event of their own and were not taken yet.
    recovered: Vec<Recovery>,
    /// Of each open group of which a part was hidden: what shows, each problem as a hash of its id, as
    /// last seen. So a problem that recovers beside a hidden one is told from one now hidden too.
    beside: HashMap<AlertKey, HashSet<u64>>,
    /// What happened to hidden groups and was not taken yet.
    changes: Vec<HiddenChange>,
    /// The kinds of problem that have had their first check.
    baselined: HashSet<ProblemKind>,
    /// Targets that could not be verified when their kind had its first check: a problem found
    /// there later was already present at that check, so it is baseline too.
    baseline_pending: HashSet<Arc<AlertKey>>,
    /// The alert kinds whose first check was partial and that have not been fully checked since:
    /// a group the first full check finds was hidden at the first, so it is baseline too.
    baseline_partial: HashSet<ProblemKind>,
    /// When each present problem with a hold-down was first seen.
    first_seen: HashMap<Arc<ProblemId>, Timestamp>,
    window: RateWindow,
    unavailable_since: Option<Timestamp>,
    unavailable_reported: bool,
    /// When it was last reported unavailable, so a flapping cluster reports once per window.
    unavailable_announced: Option<Timestamp>,
    /// Since when nothing is known of the cluster, if so: time that does not count for the grace of
    /// its outage.
    unknown_since: Option<Timestamp>,
    /// Why the outage reported goes on, while it is one of a watched cluster: see [`outage`].
    outage_reason: Option<CoverageLoss>,
    /// What happened to it and was not taken yet.
    outage_changes: Vec<OutageChange>,
    /// How many groups of each kind did not fit when it was last checked, so only growth is
    /// reported. A kind that cannot be checked keeps its count.
    last_untracked: HashMap<ProblemKind, u32>,
    /// It has had a pass that could read it. One tracked only because it was expected to be
    /// readable has not, and is dropped once that expectation ends.
    read: bool,
    /// Its last pass came from a kept feed, judged by the coverage-loss policy.
    kept: bool,
    /// Its last pass verified some kind, so the ordinary policy would have read it.
    verified_any: bool,
}

/// Which outage policy judges a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    /// Any verified kind ends an outage; one reports after [`AlertConfig::unavailable_after`].
    Ordinary,
    /// A kept feed: only a full check (`None`) ends an outage, and a loss reports after
    /// [`AlertConfig::coverage_loss_after`].
    Kept(Option<CoverageLoss>),
    /// As [`Self::Kept`] with a loss, which is not told yet: whether to tell it is not known.
    KeptUntold(CoverageLoss),
    /// Whether it is still kept watching is not known. An outage of a kept feed is neither
    /// reported nor over, except by a full check. Any other cluster is judged as
    /// [`Self::Ordinary`].
    Unsure,
}

/// Availability changes sent across all clusters in the current window. A change held back here
/// is not lost: the cluster's state still differs from what was reported, so a later pass sends
/// it, and one that reverts first sends nothing.
#[derive(Clone, Copy, Debug, Default)]
struct AvailabilityBudget {
    start: Option<Timestamp>,
    sent: u32,
}

impl AvailabilityBudget {
    fn take(&mut self, now: Timestamp, config: &AlertConfig) -> bool {
        let expired = self
            .start
            .is_none_or(|start| start > now || now.duration_since(start) >= config.burst_window);
        if expired {
            self.start = Some(now);
            self.sent = 0;
        }
        if self.sent >= config.burst_limit {
            return false;
        }
        self.sent += 1;
        true
    }
}

/// What the app-wide budget held back for one cluster.
#[derive(Clone, Copy, Debug, Default)]
struct HeldCounts {
    new: u32,
    resolved: u32,
    untracked: u32,
    highest: Option<ProblemSeverity>,
}

/// What all clusters together may deliver per window, so one change that touches many clusters,
/// such as a lower threshold, cannot flood the desktop. Individual alerts stop at twice a
/// cluster's limit, and warnings at half of that, so critical alerts always keep a share. One
/// cluster's summary goes out as usual; the rest wait here and leave as one message.
#[derive(Clone, Debug, Default)]
struct FleetBudget {
    start: Option<Timestamp>,
    raised: u32,
    resolved: u32,
    summaries: u32,
    combined_sent: bool,
    held: BTreeMap<Arc<str>, HeldCounts>,
}

impl FleetBudget {
    const DIRECT_SUMMARIES: u32 = 1;

    fn roll(&mut self, now: Timestamp, config: &AlertConfig) {
        let expired = self
            .start
            .is_none_or(|start| start > now || now.duration_since(start) >= config.burst_window);
        if expired {
            self.start = Some(now);
            self.raised = 0;
            self.resolved = 0;
            self.summaries = 0;
            self.combined_sent = false;
        }
    }

    fn take_raised(&mut self, severity: ProblemSeverity, config: &AlertConfig) -> bool {
        let limit = match severity {
            ProblemSeverity::Critical => config.burst_limit.saturating_mul(2),
            ProblemSeverity::Warning => config.burst_limit,
        };
        let free = self.raised < limit;
        self.raised += u32::from(free);
        free
    }

    fn take_resolved(&mut self, config: &AlertConfig) -> bool {
        let free = self.resolved < config.burst_limit.saturating_mul(2);
        self.resolved += u32::from(free);
        free
    }

    /// Passes a cluster's summary on, or holds it for the combined one.
    fn route(&mut self, event: Option<AlertEvent>) -> Option<AlertEvent> {
        let event = event?;
        if self.summaries < Self::DIRECT_SUMMARIES {
            self.summaries += 1;
            return Some(event);
        }
        if let AlertEvent::Summary(summary) = &event {
            let held = self.held.entry(Arc::clone(&summary.cluster)).or_default();
            held.new = held.new.saturating_add(summary.new);
            held.resolved = held.resolved.saturating_add(summary.resolved);
            held.untracked = held.untracked.saturating_add(summary.untracked);
            held.highest = held.highest.max(summary.highest);
            return None;
        }
        Some(event)
    }

    /// Everything held, at most once per window: a single cluster's as its own summary.
    fn take_combined(&mut self) -> Option<AlertEvent> {
        if self.combined_sent || self.held.is_empty() {
            return None;
        }
        self.combined_sent = true;
        let held = std::mem::take(&mut self.held);
        let clusters = saturating_u32(held.len());
        let first = held.keys().next().map(Arc::clone)?;
        let total = held
            .values()
            .fold(HeldCounts::default(), |sum, one| HeldCounts {
                new: sum.new.saturating_add(one.new),
                resolved: sum.resolved.saturating_add(one.resolved),
                untracked: sum.untracked.saturating_add(one.untracked),
                highest: sum.highest.max(one.highest),
            });
        Some(if clusters == 1 {
            AlertEvent::Summary(AlertSummary {
                cluster: first,
                new: total.new,
                resolved: total.resolved,
                untracked: total.untracked,
                highest: total.highest,
            })
        } else {
            AlertEvent::FleetSummary(FleetSummary {
                first,
                clusters,
                new: total.new,
                resolved: total.resolved,
                untracked: total.untracked,
                highest: total.highest,
            })
        })
    }
}

impl ClusterState {
    fn report_loss(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        reason: Option<CoverageLoss>,
        config: &AlertConfig,
        budget: &mut AvailabilityBudget,
    ) -> Option<AlertEvent> {
        let since = *self.unavailable_since.get_or_insert(now);
        let delay = if reason.is_some() {
            config.coverage_loss_after
        } else {
            config.unavailable_after
        };
        let spaced = self
            .unavailable_announced
            .is_none_or(|at| now.duration_since(at) >= config.burst_window);
        if !self.unavailable_reported
            && spaced
            && now.duration_since(since) >= delay
            && budget.take(now, config)
        {
            self.unavailable_reported = true;
            self.unavailable_announced = Some(now);
            self.outage_reason = reason;
            return Some(AlertEvent::ClusterUnavailable {
                cluster: Arc::clone(cluster),
                open: saturating_u32(
                    self.tracked
                        .values()
                        .filter(|entry| entry.status == Status::Unknown && !entry.hidden)
                        .count(),
                ),
                reason,
            });
        }
        None
    }

    fn new(now: Timestamp) -> Self {
        Self {
            tracked: HashMap::new(),
            recovered: Vec::new(),
            beside: HashMap::new(),
            changes: Vec::new(),
            baselined: HashSet::new(),
            baseline_pending: HashSet::new(),
            baseline_partial: HashSet::new(),
            first_seen: HashMap::new(),
            window: RateWindow::new(now),
            unavailable_since: None,
            unavailable_reported: false,
            unavailable_announced: None,
            unknown_since: None,
            outage_reason: None,
            outage_changes: Vec::new(),
            last_untracked: HashMap::new(),
            read: false,
            kept: false,
            verified_any: false,
        }
    }

    /// Moves to `policy`. A switch restarts any pending outage, so neither policy's grace counts
    /// time spent under the other. Returns whether the cluster just left Keep Watching.
    fn enter(&mut self, policy: Policy) -> bool {
        let kept = matches!(policy, Policy::Kept(_) | Policy::KeptUntold(_));
        if self.kept == kept || policy == Policy::Unsure {
            return false;
        }
        self.kept = kept;
        self.unavailable_since = None;
        !kept
    }

    /// Pulls stored times back to `now`, so a wall clock set back cannot stall a timer.
    fn clamp_times(&mut self, now: Timestamp) {
        self.window.start = self.window.start.min(now);
        self.unavailable_since = self.unavailable_since.map(|since| since.min(now));
        self.unavailable_announced = self.unavailable_announced.map(|at| at.min(now));
        self.unknown_since = self.unknown_since.map(|since| since.min(now));
        for first in self.first_seen.values_mut() {
            *first = (*first).min(now);
        }
        for entry in self.tracked.values_mut() {
            if let Status::Clearing { since } = &mut entry.status {
                *since = (*since).min(now);
            }
        }
    }
}

/// A recovery with no [`AlertEvent::Resolved`] of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub alert: Alert,
    /// A summary counts it. Otherwise it had no alert of its own in this engine.
    pub in_summary: bool,
}

/// One cluster's incident state, moved from one engine to another by
/// [`AlertEngine::take_history`] and [`AlertEngine::adopt_history`].
#[derive(Debug)]
pub struct ClusterHistory(ClusterState);

/// A group seen in the current pass.
struct Seen {
    /// It updated a tracked group, so it is not new.
    known: Cell<bool>,
    /// Some of it shows.
    visible: bool,
    affected: u32,
    summary: &'static str,
}

/// The alert decisions for a set of clusters; see the [module docs](self).
///
/// A pass over a copy can be dropped whole, leaving no trace here. A copy shares the names it
/// holds, so it costs no allocation per problem.
#[derive(Clone, Debug, Default)]
pub struct AlertEngine {
    config: AlertConfig,
    clusters: HashMap<Arc<str>, ClusterState>,
    availability: AvailabilityBudget,
    fleet: FleetBudget,
}

impl AlertEngine {
    /// An engine with no history.
    pub fn new(config: AlertConfig) -> Self {
        Self {
            config,
            clusters: HashMap::new(),
            availability: AvailabilityBudget::default(),
            fleet: FleetBudget::default(),
        }
    }

    /// Change the grace period without losing pending outages or problem baselines.
    pub fn set_coverage_loss_after(&mut self, delay: SignedDuration) {
        self.config.coverage_loss_after = delay;
    }

    /// Whether `cluster` has history here.
    pub fn tracks(&self, cluster: &str) -> bool {
        self.clusters.contains_key(cluster)
    }

    /// Marks every group of `cluster` unknown because its data cannot be read for a moment. Sends
    /// nothing, cancels any pending outage and restarts cooldowns on the next real check.
    pub fn mark_unknown(&mut self, cluster: &str) {
        if let Some(state) = self.clusters.get_mut(cluster) {
            state.unavailable_since = None;
            state.mark_groups_unknown();
        }
    }

    /// Applies one pass over `cluster` at time `now`, returning what to deliver.
    ///
    /// Problems naming another cluster are ignored. An unavailable cluster that has never
    /// been read has nothing to keep and is not tracked; see
    /// [`Self::observe_expected_unavailable`] for one that should be readable. An outage started
    /// that way, for a cluster still never read, ends here without a report.
    pub fn observe(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        snapshot: ClusterSnapshot<'_>,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        self.observe_pass(cluster, now, snapshot, Policy::Ordinary)
    }

    /// A full check of a kept feed: it ends a coverage loss, as [`Self::observe`] would.
    pub fn observe_full_check(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        snapshot: ClusterSnapshot<'_>,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        self.observe_pass(cluster, now, snapshot, Policy::Kept(None))
    }

    /// Report a missing or incomplete check on a kept feed. Use [`Self::observe_full_check`] for
    /// the next full check. A partial pass still judges the kinds it verified.
    pub fn observe_coverage_loss(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        snapshot: ClusterSnapshot<'_>,
        reason: CoverageLoss,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        self.observe_pass(cluster, now, snapshot, Policy::Kept(Some(reason)))
    }

    /// A pass over a cluster of which it is not known now whether it is still kept watching, as a
    /// file that says so can't be read. Only a full check changes anything of its outage: it ends it.
    pub fn observe_unsure(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        snapshot: ClusterSnapshot<'_>,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        self.observe_pass(cluster, now, snapshot, Policy::Unsure)
    }

    fn observe_pass(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        snapshot: ClusterSnapshot<'_>,
        policy: Policy,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        let kept = self.clusters.get(cluster).is_some_and(|state| state.kept);
        let policy = if policy == Policy::Unsure && !kept {
            Policy::Ordinary
        } else {
            policy
        };
        if let Some(state) = self.clusters.get_mut(cluster) {
            match policy {
                Policy::Unsure => state.pause(now),
                _ => state.go_on(now),
            }
        }
        match snapshot {
            ClusterSnapshot::Unavailable => {
                let kept = match policy {
                    Policy::Kept(loss) => {
                        let loss = loss.unwrap_or(CoverageLoss::Unreachable);
                        Some(Policy::Kept(Some(loss)))
                    }
                    Policy::KeptUntold(_) => Some(policy),
                    Policy::Ordinary | Policy::Unsure => None,
                };
                if let Some(policy) = kept {
                    self.admit(cluster, now)?;
                    return Ok(self.observe_unavailable(cluster, now, policy));
                }
                if policy != Policy::Unsure && self.expected_only(cluster) {
                    self.forget(cluster);
                }
                Ok(self.observe_unavailable(cluster, now, policy))
            }
            ClusterSnapshot::Available {
                problems,
                unchecked,
                unverified,
                partial,
                hidden,
            } => {
                self.admit(cluster, now)?;
                if let Some(state) = self.clusters.get_mut(cluster) {
                    state.read = true;
                }
                let pass = ReadPass {
                    problems,
                    unchecked,
                    unverified,
                    partial,
                    hidden,
                };
                Ok(self.observe_available(cluster, now, &pass, policy))
            }
        }
    }

    /// [`Self::observe`] of an unavailable cluster that should be readable, such as one kept
    /// watching: its outage starts even if it has never been read, so one that stays unreachable
    /// from launch is reported as unavailable, as one that dropped is. Its first read is still a
    /// baseline.
    pub fn observe_expected_unavailable(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        self.observe_coverage_loss(
            cluster,
            now,
            ClusterSnapshot::Unavailable,
            CoverageLoss::Unreachable,
        )
    }

    /// Whether `cluster` is tracked only for an outage expected by
    /// [`Self::observe_expected_unavailable`]: never read, and not reported. Once reported, it is
    /// kept, so its recovery is reported too.
    pub fn expected_only(&self, cluster: &str) -> bool {
        self.clusters
            .get(cluster)
            .is_some_and(|state| !state.read && !state.unavailable_reported)
    }

    /// Starts tracking `cluster` with no history, unless it already is.
    fn admit(&mut self, cluster: &Arc<str>, now: Timestamp) -> Result<(), ClusterLimitReached> {
        if !self.clusters.contains_key(cluster) {
            if self.clusters.len() >= MAX_CLUSTERS {
                return Err(ClusterLimitReached);
            }
            self.clusters
                .insert(Arc::clone(cluster), ClusterState::new(now));
        }
        Ok(())
    }

    /// Drops all history for a cluster, so its next check is a baseline again.
    pub fn forget(&mut self, cluster: &str) {
        self.clusters.remove(cluster);
        self.fleet.held.remove(cluster);
    }

    /// Removes `cluster`'s history and returns it, to carry to another engine. What was waiting
    /// for a summary is dropped, so the move sends no burst of what was counted before.
    pub fn take_history(&mut self, cluster: &str) -> Option<ClusterHistory> {
        self.fleet.held.remove(cluster);
        let mut state = self.clusters.remove(cluster)?;
        state.window.drop_pending();
        Some(ClusterHistory(state))
    }

    /// Continues `cluster` from `history` taken from another engine, so what was open there is
    /// neither raised again nor lost when it resolves. Dropped if this engine is full.
    pub fn adopt_history(&mut self, cluster: &Arc<str>, history: ClusterHistory) {
        if self.clusters.len() < MAX_CLUSTERS || self.clusters.contains_key(cluster) {
            self.clusters.insert(Arc::clone(cluster), history.0);
        }
    }

    /// The groups of `cluster` that recovered since this was last asked without a
    /// [`AlertEvent::Resolved`]: told only in a summary, or present since the first check. An
    /// earlier alert about one, of this run or another, is over. It comes before the events of the
    /// same pass.
    pub fn take_recovered(&mut self, cluster: &str) -> Vec<Recovery> {
        self.clusters
            .get_mut(cluster)
            .map(|state| std::mem::take(&mut state.recovered))
            .unwrap_or_default()
    }

    /// What the app-wide budget held back, at most once per window. Call after each full pass.
    pub fn take_fleet_summary(&mut self, now: Timestamp) -> Option<AlertEvent> {
        self.fleet.roll(now, &self.config);
        self.fleet.take_combined()
    }

    /// The groups tracked for a cluster, most urgent first.
    pub fn open(&self, cluster: &str) -> Vec<OpenAlert> {
        let Some(state) = self.clusters.get(cluster) else {
            return Vec::new();
        };
        let mut open: Vec<OpenAlert> = state
            .tracked
            .iter()
            .filter(|(_, entry)| !entry.hidden)
            .map(|(key, entry)| OpenAlert {
                key: AlertKey::clone(key),
                state: if entry.status == Status::Unknown {
                    OpenAlertState::Unknown
                } else {
                    OpenAlertState::Open
                },
                affected: entry.affected,
            })
            .collect();
        open.sort_by(|a, b| alert_order(a.key.borrowed()).cmp(&alert_order(b.key.borrowed())));
        open
    }

    fn observe_unavailable(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        policy: Policy,
    ) -> Vec<AlertEvent> {
        let Some(state) = self.clusters.get_mut(cluster) else {
            return Vec::new();
        };
        state.enter(policy);
        state.verified_any = false;
        let reason = match policy {
            Policy::Kept(loss) => loss,
            Policy::KeptUntold(loss) => Some(loss),
            Policy::Ordinary | Policy::Unsure => None,
        };
        state.clamp_times(now);
        state.window.roll(now, self.config.burst_window);
        self.fleet.roll(now, &self.config);
        for entry in state.tracked.values_mut() {
            entry.status = Status::Unknown;
        }
        let mut events = Vec::new();
        if policy != Policy::Unsure {
            state.miss(now, reason);
        }
        if !matches!(policy, Policy::Unsure | Policy::KeptUntold(_)) {
            events.extend(state.report_loss(
                cluster,
                now,
                reason,
                &self.config,
                &mut self.availability,
            ));
        }
        events.extend(self.fleet.route(state.window.take_summary(cluster)));
        events
    }

    fn observe_available(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        pass: &ReadPass<'_>,
        policy: Policy,
    ) -> Vec<AlertEvent> {
        let config = self.config;
        let Some(state) = self.clusters.get_mut(cluster) else {
            return Vec::new();
        };
        let left_kept = state.enter(policy);
        let loss = match policy {
            Policy::Kept(loss) => loss,
            Policy::KeptUntold(loss) => Some(loss),
            Policy::Ordinary | Policy::Unsure => None,
        };
        state.clamp_times(now);
        state.window.roll(now, config.burst_window);
        self.fleet.roll(now, &config);

        let mut events = Vec::new();
        // Built once, so each lookup below is constant time: a cluster can hold thousands of
        // targets that cannot be verified.
        let unverified: HashSet<&AlertKey> = pass.unverified.iter().collect();
        let coverage = Coverage::of(cluster, pass, &state.baselined);
        let unchecked = coverage.unchecked.as_slice();
        // A kept feed must pass a full check. Other feeds recover on any verified kind.
        let verified_any = ALL_KINDS.iter().any(|kind| !unchecked.contains(kind));
        let full = unchecked.is_empty() && pass.unverified.is_empty();
        let readable = loss.is_none() && verified_any && (policy != Policy::Unsure || full);
        if readable {
            state.unavailable_since = None;
        }
        // Turning Keep Watching off on a cluster that was already partly read, and still is,
        // changes the policy, not the cluster: the coverage loss reported under it closes without
        // a recovery. A full check is a real recovery.
        if left_kept && readable && state.verified_any && !full {
            state.end_outage();
            state.unavailable_reported = false;
        }
        state.verified_any = verified_any;
        if state.unavailable_reported && readable && self.availability.take(now, &config) {
            state.unavailable_reported = false;
            state.outage_reason = None;
            events.push(AlertEvent::ClusterAvailable {
                cluster: Arc::clone(cluster),
            });
        }

        hidden::keep_cooldowns(state, cluster, pass, &coverage);
        let waiting = update_hold_downs(state, cluster, pass, &coverage, now, &config);
        let (seen, mut untracked) = group(cluster, pass, unchecked, &waiting);
        let Updated { resolved, shown } = update_tracked(
            state,
            cluster,
            &seen,
            &coverage,
            &unverified,
            now,
            config.cooldown,
        );
        for (key, entry) in resolved {
            if entry.hidden {
                state.changes.push(HiddenChange::Recovered(key));
                continue;
            }
            if !entry.raised {
                state.recovered.push(Recovery {
                    alert: alert(cluster, key, &entry),
                    in_summary: false,
                });
                continue;
            }
            if state.window.resolved < config.burst_limit && self.fleet.take_resolved(&config) {
                state.window.resolved += 1;
                events.push(AlertEvent::Resolved(alert(cluster, key, &entry)));
            } else {
                state.window.pending_resolved += 1;
                state.recovered.push(Recovery {
                    alert: alert(cluster, key, &entry),
                    in_summary: true,
                });
            }
        }

        // A group is copied to its own key only once it is tracked.
        let mut new: Vec<(KeyRef<'_>, Seen)> = seen
            .into_iter()
            .filter(|(_, group)| !group.known.get())
            .collect();
        new.sort_by(|(a, _), (b, _)| alert_order(*a).cmp(&alert_order(*b)));
        let mut over_capacity = HashSet::new();
        let first_checked: Vec<ProblemKind> = ALL_KINDS
            .into_iter()
            .filter(|kind| !unchecked.contains(kind) && !state.baselined.contains(kind))
            .collect();
        let mut room_taken = state.tracked.len() - state.hidden_count();
        for (key, group) in new {
            if !group.visible {
                state.hide_new(cluster, key.to_key(), &group);
                continue;
            }
            // Hidden until this pass, and to be told.
            let due = !shown.is_empty() && shown.contains(&key.to_key());
            if room_taken >= tracking_limit(key.kind.severity()) {
                *untracked.entry(key.kind).or_default() += 1;
                over_capacity.insert(key.kind);
                if due {
                    let key = key.to_key();
                    let change = HiddenChange::Summarised(key);
                    state.changes.push(change);
                }
                continue;
            }
            room_taken += 1;
            let key = key.to_key();
            let baseline = !due
                && !config.alert_on_existing
                && (!state.baselined.contains(&key.kind)
                    || state.baseline_pending.contains(&key)
                    || (state.baseline_partial.contains(&key.kind)
                        && !coverage.partial.contains(&key.kind)));
            let mut raised = false;
            if !baseline {
                if state.window.raised < config.burst_limit
                    && self.fleet.take_raised(key.kind.severity(), &config)
                {
                    state.window.raised += 1;
                    raised = true;
                } else {
                    state.window.pending_new += 1;
                    let severity = key.kind.severity();
                    state.window.pending_highest = state.window.pending_highest.max(Some(severity));
                }
            }
            let entry = Tracked {
                status: Status::Open,
                raised,
                hidden: false,
                affected: group.affected,
                summary: group.summary,
            };
            if raised {
                events.push(AlertEvent::Raised(alert(cluster, key.clone(), &entry)));
            } else if due {
                let change = HiddenChange::Summarised(key.clone());
                state.changes.push(change);
            }
            state.tracked.insert(Arc::new(key), entry);
        }

        state.baseline_pending.extend(
            pass.unverified
                .iter()
                .filter(|key| first_checked.contains(&key.kind))
                .map(|key| Arc::new(key.clone())),
        );
        state
            .baseline_pending
            .retain(|key| unverified.contains(&**key));
        state.baseline_partial.extend(
            first_checked
                .iter()
                .map(|kind| alert_kind(*kind))
                .filter(|kind| coverage.partial.contains(kind)),
        );
        state.baseline_partial.retain(|kind| {
            coverage.partial.contains(kind) || unchecked.iter().any(|k| alert_kind(*k) == *kind)
        });
        for kind in ALL_KINDS {
            if !unchecked.contains(&kind) {
                state.baselined.insert(kind);
            }
        }
        // A kind judged only in part may hold more than it shows: its count only grows.
        for kind in ALL_KINDS.into_iter().filter(|k| !unchecked.contains(k)) {
            let count = untracked.get(&kind).copied().unwrap_or(0);
            let last = state.last_untracked.get(&kind).copied().unwrap_or(0);
            if count >= last || !coverage.partly(kind) {
                state.last_untracked.insert(kind, count);
            }
            if count > last {
                state.window.pending_untracked += count - last;
                if over_capacity.contains(&kind) {
                    state.window.pending_highest =
                        state.window.pending_highest.max(Some(kind.severity()));
                }
            }
        }
        if loss.is_some() {
            state.miss(now, loss);
            if !matches!(policy, Policy::KeptUntold(_)) {
                let budget = &mut self.availability;
                events.extend(state.report_loss(cluster, now, loss, &config, budget));
            }
        }
        events.extend(self.fleet.route(state.window.take_summary(cluster)));
        events
    }
}

/// Most urgent first, then by key, so results do not depend on snapshot or hash order.
fn alert_order(key: KeyRef<'_>) -> (Reverse<ProblemSeverity>, KeyRef<'_>) {
    (Reverse(key.kind.severity()), key)
}

/// How many groups may be tracked before a new group of this severity no longer fits.
fn tracking_limit(severity: ProblemSeverity) -> usize {
    match severity {
        ProblemSeverity::Critical => MAX_TRACKED_PER_CLUSTER,
        ProblemSeverity::Warning => MAX_TRACKED_PER_CLUSTER - CRITICAL_RESERVED_PER_CLUSTER,
    }
}

/// One pass over an available cluster, as [`ClusterSnapshot::Available`] holds it.
struct ReadPass<'a> {
    problems: &'a [Problem],
    unchecked: &'a [ProblemKind],
    unverified: &'a [AlertKey],
    partial: &'a [ProblemKind],
    hidden: &'a [Problem],
}

impl<'a> ReadPass<'a> {
    /// Every current problem, those that show first, and whether each does.
    fn all(&self) -> impl Iterator<Item = (&'a Problem, bool)> + use<'a> {
        let shown = self.problems.iter().map(|problem| (problem, true));
        shown.chain(self.hidden.iter().map(|problem| (problem, false)))
    }
}

/// What a pass can judge.
struct Coverage<'a> {
    /// The kinds of which nothing is judged: those the caller named and did not list as partial,
    /// and one not yet baselined with a problem of unknown owner. See
    /// [unknown owners](self#unknown-owners).
    unchecked: Vec<ProblemKind>,
    /// The alert kinds whose problems found are certain, though others may be missing. See
    /// [partly checked kinds](self#partly-checked-kinds).
    partial: Vec<ProblemKind>,
    /// The kinds and namespaces with a problem of unknown owner, which may be any workload's
    /// there.
    unknown_owners: HashSet<(ProblemKind, &'a str)>,
    /// The alert kinds in [`Self::unknown_owners`].
    unknown_owner_kinds: HashSet<ProblemKind>,
}

impl<'a> Coverage<'a> {
    fn of(cluster: &Arc<str>, pass: &ReadPass<'a>, baselined: &HashSet<ProblemKind>) -> Self {
        let mut unchecked: Vec<ProblemKind> = pass
            .unchecked
            .iter()
            .filter(|kind| !pass.partial.contains(kind))
            .copied()
            .collect();
        let partial = pass
            .partial
            .iter()
            .filter(|kind| pass.unchecked.contains(kind))
            .map(|kind| alert_kind(*kind))
            .collect();
        let mut unknown_owners = HashSet::new();
        for (problem, _) in pass.all() {
            let kind = problem.kind();
            if problem.owner_known || *problem.id.cluster != **cluster || unchecked.contains(&kind)
            {
                continue;
            }
            match problem_namespace(problem) {
                Some(namespace) if baselined.contains(&kind) => {
                    unknown_owners.insert((alert_kind(kind), namespace));
                }
                _ => unchecked.push(kind),
            }
        }
        let unknown_owner_kinds = unknown_owners.iter().map(|(kind, _)| *kind).collect();
        Self {
            unchecked,
            partial,
            unknown_owners,
            unknown_owner_kinds,
        }
    }

    /// Whether a group of `key` may be present although this pass did not see it.
    fn may_hide(&self, key: &AlertKey) -> bool {
        if self.partial.contains(&key.kind) {
            return true;
        }
        match &key.subject {
            AlertSubject::Workload { namespace, .. } => self
                .unknown_owners
                .contains(&(key.kind, namespace.as_str())),
            _ => false,
        }
    }

    /// Whether `kind` was judged only in part.
    fn partly(&self, kind: ProblemKind) -> bool {
        let kind = alert_kind(kind);
        self.partial.contains(&kind) || self.unknown_owner_kinds.contains(&kind)
    }
}

/// The namespace of a pod or container problem, the only ones whose owner can be unknown.
pub(crate) fn problem_namespace(problem: &Problem) -> Option<&str> {
    match &problem.id.subject {
        ProblemSubject::Pod { namespace, .. } | ProblemSubject::Container { namespace, .. } => {
            Some(namespace)
        }
        _ => None,
    }
}

/// Updates the [hold-down](self#hold-down) waits from a pass, returning the problems still held.
fn update_hold_downs<'a>(
    state: &mut ClusterState,
    cluster: &Arc<str>,
    pass: &ReadPass<'a>,
    coverage: &Coverage<'_>,
    now: Timestamp,
    config: &AlertConfig,
) -> HashSet<&'a ProblemId> {
    let unchecked = coverage.unchecked.as_slice();
    let mut present = HashSet::new();
    let mut waiting = HashSet::new();
    let open: HashSet<KeyRef<'_>> = state
        .tracked
        .iter()
        .filter(|(_, entry)| !entry.cooldown_over(now, config.cooldown))
        .map(|(key, _)| key.borrowed())
        .collect();
    for (problem, _) in pass.all() {
        if *problem.id.cluster != **cluster || unchecked.contains(&problem.kind()) {
            continue;
        }
        let Some(hold_down) = problem.hold_down() else {
            continue;
        };
        present.insert(&problem.id);
        // Only a problem seen for the first time is copied.
        let first = match state.first_seen.get(&problem.id) {
            Some(first) => *first,
            None => {
                state.first_seen.insert(Arc::new(problem.id.clone()), now);
                now
            }
        };
        if now.duration_since(first) >= hold_down {
            continue;
        }
        let baseline = !config.alert_on_existing && !state.baselined.contains(&problem.kind());
        if !baseline && !open.contains(&KeyRef::of_problem(problem)) {
            waiting.insert(&problem.id);
        }
    }
    state.first_seen.retain(|id, _| {
        present.contains(&**id) || unchecked.contains(&id.kind) || coverage.partly(id.kind)
    });
    waiting
}

/// Groups a pass by key, returning the groups and how many problems of each kind cannot be kept.
/// Problems in `waiting`, and those of unknown owner, are left out, as if not yet seen. Copies no
/// name, so a problem already known costs no allocation.
fn group<'a>(
    cluster: &Arc<str>,
    pass: &ReadPass<'a>,
    unchecked: &[ProblemKind],
    waiting: &HashSet<&ProblemId>,
) -> (HashMap<KeyRef<'a>, Seen>, HashMap<ProblemKind, u32>) {
    let mut seen: HashMap<KeyRef<'a>, Seen> = HashMap::new();
    let mut oversized: HashMap<ProblemKind, u32> = HashMap::new();
    for (problem, visible) in pass.all() {
        if *problem.id.cluster != **cluster
            || !problem.owner_known
            || unchecked.contains(&problem.kind())
            || waiting.contains(&problem.id)
        {
            continue;
        }
        let key = KeyRef::of_problem(problem);
        if !key.subject.is_bounded() {
            if visible {
                *oversized.entry(key.kind).or_default() += 1;
            }
            continue;
        }
        let summary = problem.summary();
        let affected = if groups_external_secrets(problem.kind()) {
            saturating_u32(problem.affected)
        } else {
            1
        };
        seen.entry(key)
            .and_modify(|group| {
                // Those that show come first: the group is what shows of it.
                if group.visible && !visible {
                    return;
                }
                group.affected = group.affected.saturating_add(affected);
                group.summary = group.summary.min(summary);
            })
            .or_insert(Seen {
                known: Cell::new(false),
                visible,
                affected,
                summary,
            });
    }
    (seen, oversized)
}

/// What a pass did to the known groups.
struct Updated {
    resolved: Vec<(AlertKey, Tracked)>,
    /// Those a suppression hid until now that are to be raised.
    shown: HashSet<AlertKey>,
}

/// Updates known groups from a pass, marking them known in `seen`.
fn update_tracked(
    state: &mut ClusterState,
    cluster: &Arc<str>,
    seen: &HashMap<KeyRef<'_>, Seen>,
    coverage: &Coverage<'_>,
    unverified: &HashSet<&AlertKey>,
    now: Timestamp,
    cooldown: SignedDuration,
) -> Updated {
    let mut resolved = Vec::new();
    let mut shown = HashSet::new();
    let (changes, beside) = (&mut state.changes, &state.beside);
    // `Some(false)` lets go of a group that is to be raised as a new one.
    let mut follow = |key: &AlertKey, entry: &mut Tracked| {
        let group = seen.get(&key.borrowed())?;
        // What showed of it is gone, and what is left was hidden before: its cooldown runs.
        if !group.visible && !entry.hidden && beside.contains_key(key) {
            group.known.set(true);
            return None;
        }
        if let hidden::Met::Raise = hidden::meet(cluster, key, entry, group, changes) {
            shown.insert(key.clone());
            return Some(false);
        }
        group.known.set(true);
        entry.status = Status::Open;
        entry.affected = group.affected;
        entry.summary = group.summary;
        Some(true)
    };
    state.tracked.retain(|key, entry| {
        let key: &AlertKey = key;
        if coverage.unchecked.contains(&key.kind) {
            entry.status = Status::Unknown;
            return true;
        }
        if unverified.contains(key) || coverage.may_hide(key) {
            // A problem found is established even if the rest could not be verified, such as
            // one the operator itself reports: it updates the alert instead of raising it again.
            return follow(key, entry).unwrap_or_else(|| {
                entry.status = Status::Unknown;
                true
            });
        }
        let clearing_since = match entry.status {
            Status::Clearing { since } => Some(since),
            Status::Open | Status::Unknown => None,
        };
        // A group back after its deadline stays in `seen`, to raise as a new occurrence.
        let expired = entry.cooldown_over(now, cooldown);
        if let Some(kept) = (!expired).then(|| follow(key, entry)).flatten() {
            return kept;
        }
        let since = clearing_since.unwrap_or(now);
        if now.duration_since(since) >= cooldown {
            resolved.push((key.clone(), *entry));
            return false;
        }
        entry.status = Status::Clearing { since };
        true
    });
    resolved.sort_by(|(a, _), (b, _)| alert_order(a.borrowed()).cmp(&alert_order(b.borrowed())));
    Updated { resolved, shown }
}

fn alert(cluster: &Arc<str>, key: AlertKey, entry: &Tracked) -> Alert {
    Alert {
        cluster: Arc::clone(cluster),
        key,
        affected: entry.affected,
        summary: entry.summary,
    }
}

fn saturating_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
#[path = "alerts_tests.rs"]
mod tests;
