//! One definition of what counts as a problem, shared by lists, dashboards and notifications.
//!
//! Classification is pure and synchronous: typed Kubernetes objects and a caller-supplied clock
//! go in, typed [`Problem`]s come out. Nothing here touches the network, and each object is
//! looked at once, so a pass over a large list is linear and allocates only for what it reports.
//!
//! # Identity
//!
//! [`ProblemId`] names the cluster, the kind of problem and the exact object (by UID, so a
//! recreated object is a different one). It holds nothing that changes while a problem lasts:
//! no restart count, reason, owner or time. A notifier that keeps the ids of the last pass can tell:
//!
//! - **new**: the id was not in the last pass and has not been seen before;
//! - **already reported**: the id was in the last pass;
//! - **cleared**: the id was in the last pass and is not in this one;
//! - **came back**: the id is in this pass, not in the last, but was seen earlier.
//!
//! A crash-looping container alternates between running and back-off, so the rules below keep
//! reporting it through the short runs. Otherwise it would clear and come back on every restart.
//!
//! # Text
//!
//! [`Problem::summary`] is Flint's own wording and returns `&'static str`, so it cannot carry a
//! server-supplied message. Reasons are read only by matching known Kubernetes values
//! ([`ProblemReason`]); any other value is dropped.
//!
//! A problem may also carry a [`ProblemDetail`] for display: the limit a NodePool reached, or
//! the failing condition's message reduced to [`SafeErrorText`]. [`Problem::description`] adds
//! it to the summary. Alerts, incidents and every other text stay with the summary alone.

use std::borrow::Cow;

// module-tests: problems_tests.rs

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use k8s_openapi::api::apps::v1::{
    DaemonSet, Deployment, ReplicaSet, StatefulSet, StatefulSetSpec, StatefulSetStatus,
};
use k8s_openapi::api::autoscaling::v2::{
    HorizontalPodAutoscaler, HorizontalPodAutoscalerCondition,
};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{ContainerStateTerminated, ContainerStatus, Node, Pod, PodSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference, Time};
use k8s_openapi::jiff::{SignedDuration, Timestamp};

use crate::cluster::SafeErrorText;
use crate::discovery::api_group;
use crate::external_secrets::EsKind;
use crate::thresholds::ThresholdMetric;

/// Health reported by a Kubernetes printer's Status cell, worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StatusHealth {
    Problem,
    Waiting,
    Finished,
    Healthy,
    Unrecognized,
}

/// A `ready/total` count as a Ready column prints it (`1/2`), or `None` for other text.
pub fn ready_count(text: &str) -> Option<(u32, u32)> {
    let (ready, total) = text.trim().split_once('/')?;
    Some((ready.parse().ok()?, total.parse().ok()?))
}

/// A compound status such as `Ready,SchedulingDisabled` takes its worst component.
pub fn status_health(text: &str) -> StatusHealth {
    text.split(',')
        .map(|part| single_status_health(part.trim()))
        .min()
        .unwrap_or(StatusHealth::Unrecognized)
}

/// One status word. An `Init:` prefix names the init container phase: `Init:2/3` is progress,
/// anything else (`Init:CrashLoopBackOff`) is classified like the bare reason.
fn single_status_health(part: &str) -> StatusHealth {
    if let Some(rest) = part.strip_prefix("Init:") {
        let progress = rest.split_once('/').is_some_and(|(n, m)| {
            n.chars().all(|c| c.is_ascii_digit()) && m.chars().all(|c| c.is_ascii_digit())
        });
        return if progress {
            StatusHealth::Waiting
        } else {
            match single_status_health(rest) {
                StatusHealth::Unrecognized => StatusHealth::Waiting,
                other => other,
            }
        };
    }
    match part {
        "Pending" | "ContainerCreating" | "PodInitializing" | "Terminating" | "Waiting"
        | "Released" | "SchedulingDisabled" | "SchedulingGated" | "Unknown" => {
            StatusHealth::Waiting
        }
        "Completed" | "Succeeded" | "Complete" => StatusHealth::Finished,
        "Running" | "Ready" | "Active" | "Bound" | "Available" | "True" | "Healthy" => {
            StatusHealth::Healthy
        }
        "Failed"
        | OOM_KILLED
        | "Evicted"
        | "NotReady"
        | "Lost"
        | "False"
        | "ContainerStatusUnknown"
        | "NodeAffinity"
        | "Shutdown"
        | "Terminated" => StatusHealth::Problem,
        w if w.starts_with("Signal:") => StatusHealth::Problem,
        w if w
            .strip_prefix("ExitCode:")
            .is_some_and(|code| code.trim() != "0") =>
        {
            StatusHealth::Problem
        }
        w if w.ends_with("Error")
            || w.ends_with("BackOff")
            || ProblemReason::of_image_pull(Some(w)).is_some()
            || ProblemReason::of_job(Some(w)).is_some() =>
        {
            StatusHealth::Problem
        }
        _ => StatusHealth::Unrecognized,
    }
}

/// Restarts a container needs before a back-off counts as a crash loop.
///
/// The kubelet reports `CrashLoopBackOff` from the first failed restart, which also happens to
/// containers that fail once while a dependency comes up. With back-off delays of 10, 20 and
/// 40 seconds, three restarts mean the container has kept failing for over a minute.
pub const CRASH_LOOP_MIN_RESTARTS: i32 = 3;

/// How long a container must run to count as recovered from a crash loop.
///
/// Matches the kubelet, which resets a container's back-off after ten minutes of running. A
/// shorter run keeps the problem open between restarts; a longer previous run means the latest
/// exit was a one-off, however many restarts have added up over the container's life.
pub const CRASH_LOOP_STABLE_AFTER: SignedDuration = SignedDuration::from_secs(10 * 60);

/// The longest gap between one exit and the next start that still counts as the same crash loop.
///
/// The kubelet's restart back-off tops out at five minutes. The extra minute covers its sync
/// delay and a routine image check, so a loop at full back-off stays one problem, while a start
/// after a long outage such as an image pull failure does not continue an old loop.
pub const CRASH_LOOP_MAX_RESTART_GAP: SignedDuration = SignedDuration::from_secs(6 * 60);

/// How long after an OOM kill it is still reported.
///
/// An OOM kill is an event, but the container status remembers it until the next restart, which
/// may be weeks away. One hour keeps it visible without alarming about old history.
pub const OOM_RECENT_WINDOW: SignedDuration = SignedDuration::from_secs(60 * 60);

/// How long a node must stay not ready before it is reported.
///
/// Longer than the control plane's node-monitor grace period (under a minute by default) and
/// than a routine kubelet restart, so a brief blip does not raise an alarm.
pub const NODE_NOT_READY_GRACE: SignedDuration = SignedDuration::from_secs(2 * 60);

/// How long after registering a node may be not ready without being reported.
///
/// A joining node is not ready until its network plugin and kubelet finish starting, which can
/// take several minutes on a cloud instance.
pub const NODE_JOIN_GRACE: SignedDuration = SignedDuration::from_secs(10 * 60);

/// How long after creation a pod's image pull may fail without being reported.
///
/// The kubelet retries after 10, 20 and 40 seconds, so a brief registry error clears inside this
/// window. Every retried failure is held back alike, so a problem does not flap between them,
/// including a missing image that may still be loaded onto the node. An invalid image name can
/// never succeed and is reported at once.
pub const IMAGE_PULL_GRACE: SignedDuration = SignedDuration::from_secs(60);

/// How long after creation a workload may be short of replicas without being reported.
///
/// Covers a first start, including pulling images and passing readiness probes. StatefulSet and
/// DaemonSet status carries no timestamps, so their age is the only clock available.
pub const WORKLOAD_START_GRACE: SignedDuration = SignedDuration::from_secs(5 * 60);

/// How long a settled Deployment must report `Available=False` before it is reported.
///
/// Long enough for a replacement pod to start after a pod or node is lost.
pub const DEPLOYMENT_UNAVAILABLE_GRACE: SignedDuration = SignedDuration::from_secs(2 * 60);

/// How long a caller should keep seeing a StatefulSet or DaemonSet shortfall before alerting.
///
/// Their status has no timestamps and cannot separate a stuck pod from the last pod of a rollout
/// still starting, so a single pass cannot apply a grace. See [`Problem::hold_down`].
pub const WORKLOAD_HOLD_DOWN: SignedDuration = SignedDuration::from_secs(2 * 60);

/// How long an autoscaler may report that it cannot scale before it is reported.
///
/// Covers a new autoscaler waiting for its first metrics, which metrics-server scrapes every 15
/// to 60 seconds, and a metrics-server restart, as the Deployment grace covers a lost pod.
pub const SCALER_CANNOT_SCALE_GRACE: SignedDuration = SignedDuration::from_secs(2 * 60);

/// An autoscaler whose problems Flint reports. Each has its own dashboard count.
///
/// Every autoscaler's problems share [`ScalingIssue`] and [`ProblemSubject::Scaler`], so
/// another autoscaler adds a variant here, its classifier and its watch.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum Scaler {
    /// A HorizontalPodAutoscaler.
    Hpa,
    /// A KEDA ScaledObject, with the HorizontalPodAutoscaler it owns.
    Keda,
    /// A Karpenter NodePool, which launches nodes.
    NodePool,
    /// A Karpenter NodeClaim, one node a NodePool launched.
    NodeClaim,
}

impl Scaler {
    /// Every autoscaler.
    pub const ALL: [Self; 4] = [Self::Hpa, Self::Keda, Self::NodePool, Self::NodeClaim];

    /// Its place in [`Self::ALL`], for an array with one entry per autoscaler.
    pub const fn index(self) -> usize {
        match self {
            Self::Hpa => 0,
            Self::Keda => 1,
            Self::NodePool => 2,
            Self::NodeClaim => 3,
        }
    }

    /// The API group of its objects.
    pub const fn group(self) -> &'static str {
        match self {
            Self::Hpa => "autoscaling",
            Self::Keda => keda::GROUP,
            Self::NodePool | Self::NodeClaim => karpenter::GROUP,
        }
    }

    /// The kind of its objects.
    pub const fn kind(self) -> &'static str {
        match self {
            Self::Hpa => "HorizontalPodAutoscaler",
            Self::Keda => keda::KIND,
            Self::NodePool => karpenter::NODE_POOL,
            Self::NodeClaim => karpenter::NODE_CLAIM,
        }
    }

    /// The resource to open, unambiguous even when another group serves the same plural.
    pub const fn qualified_plural(self) -> &'static str {
        match self {
            Self::Hpa => "horizontalpodautoscalers.autoscaling",
            Self::Keda => "scaledobjects.keda.sh",
            Self::NodePool => "nodepools.karpenter.sh",
            Self::NodeClaim => "nodeclaims.karpenter.sh",
        }
    }

    /// The plural resource name within its group.
    pub const fn resource(self) -> &'static str {
        match self {
            Self::Hpa => "horizontalpodautoscalers",
            Self::Keda => keda::RESOURCE,
            Self::NodePool => karpenter::NODE_POOLS,
            Self::NodeClaim => karpenter::NODE_CLAIMS,
        }
    }
}

/// What is wrong with an autoscaler.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum ScalingIssue {
    /// It cannot read its metrics or change its target's scale. For a Karpenter NodeClaim, its
    /// node is stuck on the way into the cluster.
    CannotScale,
    /// It has wanted more than its maximum for longer than the at-limit threshold. For a
    /// Karpenter NodePool, it has reached one of its resource limits.
    AtMaximum,
}

/// What kind of problem an object has.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum ProblemKind {
    /// A container keeps failing and being restarted.
    CrashLoop,
    /// A container was recently killed for exceeding its memory limit, and is not crash-looping.
    OomKilled,
    /// A node has been not ready for longer than its grace periods.
    NodeNotReady,
    /// A Job has finished as failed.
    JobFailed,
    /// A container cannot start because its image cannot be pulled.
    ImagePull,
    /// A workload has settled with fewer ready replicas than it wants.
    WorkloadShort,
    /// A pod has stayed Pending past its threshold, with no more specific problem.
    PodPending,
    /// An autoscaler cannot scale, or has stayed at its maximum past its threshold.
    Scaling(Scaler, ScalingIssue),
    /// An External Secrets resource that needs attention.
    ExternalSecrets(crate::external_secrets::EsKind, ExternalSecretsIssue),
    /// A Helm release whose latest revision failed or is stuck pending.
    HelmRelease(HelmIssue),
    GitOps(GitOpsKind, GitOpsIssue),
}

/// What is wrong with a Helm release's latest revision.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum HelmIssue {
    /// Its status is `failed`.
    Failed,
    /// It has been `pending-install`, `pending-upgrade` or `pending-rollback` for longer than
    /// the Helm pending threshold.
    StuckPending,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum ExternalSecretsIssue {
    SyncFailed,
    StoreNotReady,
    NamespacesFailing,
    TargetMissing,
    Stale,
}

impl ProblemKind {
    /// Every kind of problem.
    pub const ALL: [Self; 32] = [
        Self::CrashLoop,
        Self::OomKilled,
        Self::ImagePull,
        Self::PodPending,
        Self::NodeNotReady,
        Self::JobFailed,
        Self::WorkloadShort,
        Self::Scaling(Scaler::Hpa, ScalingIssue::CannotScale),
        Self::Scaling(Scaler::Hpa, ScalingIssue::AtMaximum),
        Self::Scaling(Scaler::Keda, ScalingIssue::CannotScale),
        Self::Scaling(Scaler::Keda, ScalingIssue::AtMaximum),
        Self::Scaling(Scaler::NodePool, ScalingIssue::CannotScale),
        Self::Scaling(Scaler::NodePool, ScalingIssue::AtMaximum),
        Self::Scaling(Scaler::NodeClaim, ScalingIssue::CannotScale),
        Self::ExternalSecrets(EsKind::ExternalSecret, ExternalSecretsIssue::SyncFailed),
        Self::ExternalSecrets(EsKind::ExternalSecret, ExternalSecretsIssue::TargetMissing),
        Self::ExternalSecrets(EsKind::ExternalSecret, ExternalSecretsIssue::Stale),
        Self::ExternalSecrets(
            EsKind::ClusterExternalSecret,
            ExternalSecretsIssue::SyncFailed,
        ),
        Self::ExternalSecrets(
            EsKind::ClusterExternalSecret,
            ExternalSecretsIssue::NamespacesFailing,
        ),
        Self::ExternalSecrets(EsKind::SecretStore, ExternalSecretsIssue::StoreNotReady),
        Self::ExternalSecrets(
            EsKind::ClusterSecretStore,
            ExternalSecretsIssue::StoreNotReady,
        ),
        Self::HelmRelease(HelmIssue::Failed),
        Self::HelmRelease(HelmIssue::StuckPending),
        Self::GitOps(GitOpsKind::ArgoApplication, GitOpsIssue::Degraded),
        Self::GitOps(GitOpsKind::ArgoApplication, GitOpsIssue::OutOfSync),
        Self::GitOps(GitOpsKind::ArgoApplication, GitOpsIssue::SyncFailed),
        Self::GitOps(GitOpsKind::FluxKustomization, GitOpsIssue::NotReady),
        Self::GitOps(
            GitOpsKind::FluxKustomization,
            GitOpsIssue::ReconciliationFailed,
        ),
        Self::GitOps(GitOpsKind::FluxKustomization, GitOpsIssue::Suspended),
        Self::GitOps(GitOpsKind::FluxHelmRelease, GitOpsIssue::NotReady),
        Self::GitOps(
            GitOpsKind::FluxHelmRelease,
            GitOpsIssue::ReconciliationFailed,
        ),
        Self::GitOps(GitOpsKind::FluxHelmRelease, GitOpsIssue::Suspended),
    ];

    /// Wording for a group whose members may have different reasons.
    pub fn summary(self) -> &'static str {
        summary_of(self, None)
    }

    /// The API groups this kind is read from. A pod's owner is read through its ReplicaSet.
    pub const fn api_groups(self) -> &'static [&'static str] {
        match self {
            Self::CrashLoop | Self::OomKilled | Self::ImagePull | Self::PodPending => &["", "apps"],
            Self::NodeNotReady => &[""],
            Self::JobFailed => &["batch"],
            Self::WorkloadShort => &["apps"],
            Self::Scaling(Scaler::Hpa, _) => &["autoscaling"],
            // A ScaledObject's HPA reports its maximum and its metrics.
            Self::Scaling(Scaler::Keda, _) => &[keda::GROUP, "autoscaling"],
            Self::Scaling(Scaler::NodePool | Scaler::NodeClaim, _) => &[karpenter::GROUP],
            Self::ExternalSecrets(..) => &[crate::external_secrets::GROUP],
            Self::GitOps(kind, _) => kind.groups(),
            // Helm keeps releases in Secrets, or in ConfigMaps.
            Self::HelmRelease(_) => &[""],
        }
    }

    /// How urgent this kind of problem is.
    pub const fn severity(self) -> ProblemSeverity {
        match self {
            Self::CrashLoop | Self::NodeNotReady | Self::ImagePull => ProblemSeverity::Critical,
            // A scaler that cannot scale leaves its target serving at its current size.
            Self::OomKilled
            | Self::JobFailed
            | Self::WorkloadShort
            | Self::PodPending
            | Self::Scaling(..)
            | Self::ExternalSecrets(..)
            | Self::GitOps(..)
            | Self::HelmRelease(_) => ProblemSeverity::Warning,
        }
    }
}

/// How urgent a problem is. Orders from least to most urgent.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum ProblemSeverity {
    /// Something failed, but the workload or cluster may still be serving.
    Warning,
    /// Something is down or keeps failing right now.
    Critical,
}

/// A reason code from the known Kubernetes values. Anything else is not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProblemReason {
    /// The kubelet is backing off restarts of a failing container.
    CrashLoopBackOff,
    /// The container exceeded its memory limit.
    OomKilled,
    /// The kubelet reports the node as not ready.
    KubeletNotReady,
    /// The control plane stopped hearing from the node.
    NodeStatusUnknown,
    /// The Job used up its retries.
    BackoffLimitExceeded,
    /// The Job ran past its active deadline.
    DeadlineExceeded,
    /// A pod failure policy failed the Job.
    PodFailurePolicy,
    /// Some indexes of an indexed Job failed.
    FailedIndexes,
    /// An indexed Job passed its limit of failed indexes.
    MaxFailedIndexesExceeded,
    /// The latest image pull failed.
    ErrImagePull,
    /// The kubelet is backing off retries of a failing image pull.
    ImagePullBackOff,
    /// The container's image name cannot be parsed.
    InvalidImageName,
    /// The image is not on the node and the pull policy forbids pulling it.
    ErrImageNeverPull,
    /// The image registry could not be reached.
    RegistryUnavailable,
    /// The image failed signature validation.
    SignatureValidationFailed,
    /// A Deployment rollout stopped making progress within its deadline.
    ProgressDeadlineExceeded,
    /// A Deployment has fewer available replicas than its update strategy requires.
    MinimumReplicasUnavailable,
    /// An autoscaler could not read its target's scale.
    FailedGetScale,
    /// An autoscaler could not change its target's scale.
    FailedUpdateScale,
    /// An autoscaler's target has a selector it cannot use.
    InvalidSelector,
    /// An autoscaler's target selector also matches pods of another autoscaler.
    AmbiguousSelector,
    /// An autoscaler could not read a CPU or memory metric.
    FailedGetResourceMetric,
    /// An autoscaler could not read a container's CPU or memory metric.
    FailedGetContainerResourceMetric,
    /// An autoscaler could not read a pods metric.
    FailedGetPodsMetric,
    /// An autoscaler could not read an object metric.
    FailedGetObjectMetric,
    /// An autoscaler could not read an external metric.
    FailedGetExternalMetric,
    /// An autoscaler names a metric source it does not know.
    InvalidMetricSourceType,
    /// An autoscaler wants more replicas than its maximum.
    TooManyReplicas,
    /// A ScaledObject is not valid, or its target does not exist.
    ScaledObjectCheckFailed,
    /// A ScaledObject could not read its target's replicas.
    ErrorGettingCurrentReplicas,
    /// A ScaledObject's triggers fail.
    TriggerError,
    /// A ScaledObject could not change its target's replicas.
    ErrorScalingTarget,
    /// A ScaledObject's triggers fail and it holds its fallback replicas.
    FallbackExists,
    /// A NodePool's NodeClass is not ready, or not found.
    NodeClassNotReady,
    /// A NodePool failed Karpenter's validation.
    NodePoolValidationFailed,
    /// The nodes a NodePool launches keep failing to launch or register.
    NodeRegistrationUnhealthy,
    /// What a NodePool's nodes add up to has reached one of its limits.
    AtResourceLimit,
    /// A NodeClaim's node registered but has not finished initializing.
    NodeClaimNotInitialized,
    /// A NodeClaim matches several nodes.
    MultipleNodesFound,
    /// A NodeClaim's registration failed.
    NodeClaimNotRegistered,
    /// The operator could not sync data from its provider.
    SecretSyncedError,
    /// The operator could not initialize its provider's client.
    InvalidProviderConfig,
}

impl ProblemReason {
    /// Every reason.
    pub const ALL: [Self; 42] = [
        Self::CrashLoopBackOff,
        Self::OomKilled,
        Self::KubeletNotReady,
        Self::NodeStatusUnknown,
        Self::BackoffLimitExceeded,
        Self::DeadlineExceeded,
        Self::PodFailurePolicy,
        Self::FailedIndexes,
        Self::MaxFailedIndexesExceeded,
        Self::ErrImagePull,
        Self::ImagePullBackOff,
        Self::InvalidImageName,
        Self::ErrImageNeverPull,
        Self::RegistryUnavailable,
        Self::SignatureValidationFailed,
        Self::ProgressDeadlineExceeded,
        Self::MinimumReplicasUnavailable,
        Self::FailedGetScale,
        Self::FailedUpdateScale,
        Self::InvalidSelector,
        Self::AmbiguousSelector,
        Self::FailedGetResourceMetric,
        Self::FailedGetContainerResourceMetric,
        Self::FailedGetPodsMetric,
        Self::FailedGetObjectMetric,
        Self::FailedGetExternalMetric,
        Self::InvalidMetricSourceType,
        Self::TooManyReplicas,
        Self::ScaledObjectCheckFailed,
        Self::ErrorGettingCurrentReplicas,
        Self::TriggerError,
        Self::ErrorScalingTarget,
        Self::FallbackExists,
        Self::NodeClassNotReady,
        Self::NodePoolValidationFailed,
        Self::NodeRegistrationUnhealthy,
        Self::AtResourceLimit,
        Self::NodeClaimNotInitialized,
        Self::MultipleNodesFound,
        Self::NodeClaimNotRegistered,
        Self::SecretSyncedError,
        Self::InvalidProviderConfig,
    ];

    /// The Kubernetes spelling of this reason.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CrashLoopBackOff => "CrashLoopBackOff",
            Self::OomKilled => OOM_KILLED,
            Self::KubeletNotReady => "KubeletNotReady",
            Self::NodeStatusUnknown => "NodeStatusUnknown",
            Self::BackoffLimitExceeded => "BackoffLimitExceeded",
            Self::DeadlineExceeded => "DeadlineExceeded",
            Self::PodFailurePolicy => "PodFailurePolicy",
            Self::FailedIndexes => "FailedIndexes",
            Self::MaxFailedIndexesExceeded => "MaxFailedIndexesExceeded",
            Self::ErrImagePull => "ErrImagePull",
            Self::ImagePullBackOff => "ImagePullBackOff",
            Self::InvalidImageName => "InvalidImageName",
            Self::ErrImageNeverPull => "ErrImageNeverPull",
            Self::RegistryUnavailable => "RegistryUnavailable",
            Self::SignatureValidationFailed => "SignatureValidationFailed",
            Self::ProgressDeadlineExceeded => PROGRESS_DEADLINE_EXCEEDED,
            Self::MinimumReplicasUnavailable => "MinimumReplicasUnavailable",
            Self::FailedGetScale => "FailedGetScale",
            Self::FailedUpdateScale => "FailedUpdateScale",
            Self::InvalidSelector => "InvalidSelector",
            Self::AmbiguousSelector => "AmbiguousSelector",
            Self::FailedGetResourceMetric => "FailedGetResourceMetric",
            Self::FailedGetContainerResourceMetric => "FailedGetContainerResourceMetric",
            Self::FailedGetPodsMetric => "FailedGetPodsMetric",
            Self::FailedGetObjectMetric => "FailedGetObjectMetric",
            Self::FailedGetExternalMetric => "FailedGetExternalMetric",
            Self::InvalidMetricSourceType => "InvalidMetricSourceType",
            Self::TooManyReplicas => TOO_MANY_REPLICAS,
            Self::ScaledObjectCheckFailed => "ScaledObjectCheckFailed",
            Self::ErrorGettingCurrentReplicas => "ErrorGettingCurrentReplicas",
            Self::TriggerError => "TriggerError",
            Self::ErrorScalingTarget => "ErrorScalingTarget",
            Self::FallbackExists => "FallbackExists",
            Self::NodeClassNotReady => "NodeClassNotReady",
            Self::NodePoolValidationFailed => "NodePoolValidationFailed",
            Self::NodeRegistrationUnhealthy => "NodeRegistrationUnhealthy",
            Self::AtResourceLimit => "AtResourceLimit",
            Self::NodeClaimNotInitialized => "NotInitialized",
            Self::MultipleNodesFound => "MultipleNodesFound",
            Self::NodeClaimNotRegistered => "NotRegistered",
            Self::SecretSyncedError => "SecretSyncedError",
            Self::InvalidProviderConfig => "InvalidProviderConfig",
        }
    }

    /// Whether an autoscaler failed to read a metric.
    pub fn is_metric_read(self) -> bool {
        matches!(
            self,
            Self::FailedGetResourceMetric
                | Self::FailedGetContainerResourceMetric
                | Self::FailedGetPodsMetric
                | Self::FailedGetObjectMetric
                | Self::FailedGetExternalMetric
        )
    }

    fn of_hpa(reason: Option<&str>) -> Option<Self> {
        match reason? {
            "FailedGetScale" => Some(Self::FailedGetScale),
            "FailedUpdateScale" => Some(Self::FailedUpdateScale),
            "InvalidSelector" => Some(Self::InvalidSelector),
            "AmbiguousSelector" => Some(Self::AmbiguousSelector),
            "FailedGetResourceMetric" => Some(Self::FailedGetResourceMetric),
            "FailedGetContainerResourceMetric" => Some(Self::FailedGetContainerResourceMetric),
            "FailedGetPodsMetric" => Some(Self::FailedGetPodsMetric),
            "FailedGetObjectMetric" => Some(Self::FailedGetObjectMetric),
            "FailedGetExternalMetric" => Some(Self::FailedGetExternalMetric),
            "InvalidMetricSourceType" => Some(Self::InvalidMetricSourceType),
            TOO_MANY_REPLICAS => Some(Self::TooManyReplicas),
            _ => None,
        }
    }

    fn of_external_secrets(reason: Option<&str>) -> Option<Self> {
        match reason? {
            "SecretSyncedError" => Some(Self::SecretSyncedError),
            "InvalidProviderConfig" => Some(Self::InvalidProviderConfig),
            _ => None,
        }
    }

    fn of_keda(reason: Option<&str>) -> Option<Self> {
        match reason? {
            "ScaledObjectCheckFailed" => Some(Self::ScaledObjectCheckFailed),
            "ErrorGettingCurrentReplicas" => Some(Self::ErrorGettingCurrentReplicas),
            "TriggerError" => Some(Self::TriggerError),
            "ErrorScalingTarget" => Some(Self::ErrorScalingTarget),
            "FallbackExists" => Some(Self::FallbackExists),
            _ => None,
        }
    }

    fn of_image_pull(reason: Option<&str>) -> Option<Self> {
        match reason? {
            "ErrImagePull" => Some(Self::ErrImagePull),
            "ImagePullBackOff" => Some(Self::ImagePullBackOff),
            "InvalidImageName" => Some(Self::InvalidImageName),
            "ErrImageNeverPull" => Some(Self::ErrImageNeverPull),
            "RegistryUnavailable" => Some(Self::RegistryUnavailable),
            "SignatureValidationFailed" => Some(Self::SignatureValidationFailed),
            _ => None,
        }
    }

    fn of_deployment_available(reason: Option<&str>) -> Option<Self> {
        (reason? == "MinimumReplicasUnavailable").then_some(Self::MinimumReplicasUnavailable)
    }

    fn of_node(reason: Option<&str>) -> Option<Self> {
        match reason? {
            "KubeletNotReady" => Some(Self::KubeletNotReady),
            "NodeStatusUnknown" => Some(Self::NodeStatusUnknown),
            _ => None,
        }
    }

    fn of_job(reason: Option<&str>) -> Option<Self> {
        match reason? {
            "BackoffLimitExceeded" => Some(Self::BackoffLimitExceeded),
            "DeadlineExceeded" => Some(Self::DeadlineExceeded),
            "PodFailurePolicy" => Some(Self::PodFailurePolicy),
            "FailedIndexes" => Some(Self::FailedIndexes),
            "MaxFailedIndexesExceeded" => Some(Self::MaxFailedIndexesExceeded),
            _ => None,
        }
    }
}

/// A kind of workload that keeps a number of replicas running.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum WorkloadKind {
    Deployment,
    StatefulSet,
    DaemonSet,
}

impl WorkloadKind {
    /// The API group of every workload kind.
    pub(crate) const GROUP: &'static str = "apps";

    /// The Kubernetes kind.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Deployment => "Deployment",
            Self::StatefulSet => "StatefulSet",
            Self::DaemonSet => "DaemonSet",
        }
    }
}

/// The object a problem concerns. UIDs are optional only because the API types make them so.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ProblemSubject {
    /// One container of a pod, including init, sidecar and ephemeral containers.
    Container {
        namespace: String,
        pod: String,
        pod_uid: Option<String>,
        container: String,
    },
    /// A pod as a whole.
    Pod {
        namespace: String,
        name: String,
        uid: Option<String>,
    },
    /// A node.
    Node {
        name: String,
        uid: Option<String>,
    },
    /// A Job.
    Job {
        namespace: String,
        name: String,
        uid: Option<String>,
    },
    /// A Deployment, StatefulSet or DaemonSet.
    Workload {
        kind: WorkloadKind,
        namespace: String,
        name: String,
        uid: Option<String>,
    },
    /// An autoscaler. `namespace` is empty for a cluster-scoped one.
    Scaler {
        scaler: Scaler,
        namespace: String,
        name: String,
        uid: Option<String>,
    },
    GitOps {
        kind: GitOpsKind,
        namespace: String,
        name: String,
        uid: Option<String>,
    },
    ExternalSecrets(crate::external_secrets::Subject),
    /// A Helm release, named by its namespace and name: every revision is the same release.
    HelmRelease {
        namespace: String,
        name: String,
    },
}

/// The controller a problem belongs to, for grouping.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct ProblemOwner {
    /// The API group, empty for the core group.
    pub group: String,
    pub kind: String,
    pub name: String,
}

impl ProblemOwner {
    /// The controller of an object, seen through a ReplicaSet to its Deployment.
    ///
    /// A pod names only its ReplicaSet, which changes on each rollout. The Deployment is named
    /// only when `replica_set` is that ReplicaSet's metadata, matched by name, UID and namespace,
    /// and carries a controller owner reference of kind Deployment: an orphaned ReplicaSet keeps
    /// its name and pod template hash, so those prove nothing. Without verified metadata the
    /// ReplicaSet is the owner.
    pub fn of_meta(meta: &ObjectMeta, replica_set: Option<&ObjectMeta>) -> Option<Self> {
        let owner = controller_of(meta)?;
        let group = api_group(&owner.api_version);
        if group == "apps" && owner.kind == "ReplicaSet" {
            let deployment = replica_set
                .filter(|rs| {
                    rs.name.as_deref() == Some(owner.name.as_str())
                        && rs.uid.as_deref() == Some(owner.uid.as_str())
                        && rs.namespace == meta.namespace
                })
                .and_then(deployment_of);
            if let Some(deployment) = deployment {
                return Some(Self::workload(WorkloadKind::Deployment, deployment));
            }
        }
        Some(Self {
            group: group.to_owned(),
            kind: owner.kind.clone(),
            name: owner.name.clone(),
        })
    }

    /// The workload kind shared by dashboard grouping and fleet actions.
    pub fn workload_kind(&self) -> Option<WorkloadKind> {
        match (self.group.as_str(), self.kind.as_str()) {
            ("apps", "Deployment") => Some(WorkloadKind::Deployment),
            ("apps", "StatefulSet") => Some(WorkloadKind::StatefulSet),
            ("apps", "DaemonSet") => Some(WorkloadKind::DaemonSet),
            _ => None,
        }
    }

    /// A Deployment, StatefulSet or DaemonSet as an owner.
    pub fn workload(kind: WorkloadKind, name: &str) -> Self {
        Self {
            group: WorkloadKind::GROUP.to_owned(),
            kind: kind.name().to_owned(),
            name: name.to_owned(),
        }
    }
}

/// The outcome of reading a cluster's ReplicaSets, for [`ReplicaSetIndex::from_read`].
#[derive(Clone, Copy, Debug)]
pub enum ReplicaSetRead<I> {
    /// Every ReplicaSet the pods being classified could belong to.
    Complete(I),
    /// Some ReplicaSets, such as a list that failed part way through its pages. A ReplicaSet
    /// missing from these says nothing about the pod that names it, so they are not used.
    Partial(I),
    /// The read failed.
    Failed,
}

/// ReplicaSet metadata for resolving pods to their Deployments, or the fact that there is none.
///
/// Build one with [`Self::from_read`], or [`Self::unavailable`] when the ReplicaSets could not be
/// read. There is no default, so a caller has to say which it is. A pod's owner is known only if a
/// complete read holds its ReplicaSet; see [`Problem::owner_known`].
///
/// Looked up by the UID in the pod's owner reference, within the pod's namespace, so a ReplicaSet
/// recreated under the same name or one in another namespace is never mistaken for the owner.
/// ReplicaSets without a UID cannot be matched and are left out.
#[derive(Clone, Debug)]
pub struct ReplicaSetIndex<'a> {
    /// `None` when the ReplicaSets could not be read.
    by_uid: Option<HashMap<&'a str, &'a ObjectMeta>>,
}

/// Test fixtures hold bare metadata. Production code goes through [`ReplicaSetIndex::from_read`],
/// so that collecting a partial list cannot state that it is complete.
#[cfg(test)]
impl<'a> FromIterator<&'a ObjectMeta> for ReplicaSetIndex<'a> {
    fn from_iter<I: IntoIterator<Item = &'a ObjectMeta>>(replica_sets: I) -> Self {
        Self::complete(replica_sets)
    }
}

impl<'a> ReplicaSetIndex<'a> {
    /// The index for the outcome of a read. Only a complete read can resolve an owner: a partial
    /// or failed one is [`Self::unavailable`], never an empty set of owners.
    pub fn from_read(read: ReplicaSetRead<impl IntoIterator<Item = &'a ReplicaSet>>) -> Self {
        match read {
            ReplicaSetRead::Complete(replica_sets) => Self::complete(
                replica_sets
                    .into_iter()
                    .map(|replica_set| &replica_set.metadata),
            ),
            ReplicaSetRead::Partial(_) | ReplicaSetRead::Failed => Self::unavailable(),
        }
    }

    fn complete(replica_sets: impl IntoIterator<Item = &'a ObjectMeta>) -> Self {
        let by_uid = replica_sets
            .into_iter()
            .filter_map(|meta| Some((meta.uid.as_deref()?, meta)))
            .collect();
        Self {
            by_uid: Some(by_uid),
        }
    }
}

impl ReplicaSetIndex<'_> {
    /// The ReplicaSets could not be read in this pass.
    pub fn unavailable() -> Self {
        Self { by_uid: None }
    }

    /// The owner of `pod`, and whether it is known.
    fn resolve(&self, pod: &ObjectMeta) -> (Option<ProblemOwner>, bool) {
        let Some(controller) = controller_of(pod) else {
            return (None, true);
        };
        if controller.kind != "ReplicaSet" || api_group(&controller.api_version) != "apps" {
            return (ProblemOwner::of_meta(pod, None), true);
        }
        let replica_set = self
            .by_uid
            .as_ref()
            .and_then(|read| read.get(controller.uid.as_str()).copied())
            .filter(|rs| {
                rs.namespace == pod.namespace && rs.name.as_deref() == Some(&controller.name)
            });
        (
            ProblemOwner::of_meta(pod, replica_set),
            replica_set.is_some(),
        )
    }
}

/// The stable identity of a problem; see the [module docs](self#identity).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProblemId {
    /// The caller-supplied cluster. Shared, so a large pass does not copy it per problem.
    pub cluster: Arc<str>,
    pub kind: ProblemKind,
    pub subject: ProblemSubject,
}

/// One current problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub id: ProblemId,
    /// The workload to group this under. Never part of the identity.
    ///
    /// For a container, its pod's controller, resolved to the Deployment when the ReplicaSet's
    /// metadata was supplied. For a Job, its controller, such as a CronJob. For a Deployment,
    /// StatefulSet or DaemonSet, itself. `None` for a node or an object with no controller.
    pub owner: Option<ProblemOwner>,
    /// Whether `owner` is the real controller. False for a pod whose ReplicaSet is not in a
    /// complete read: `owner` then names that ReplicaSet, though a Deployment may control it, and
    /// must not be used as an identity. The alert engine treats the kind as unchecked.
    pub owner_known: bool,
    /// Per-cluster wait for an undated problem. See [`Problem::hold_down`].
    pub configured_hold_down: Option<SignedDuration>,
    /// Failing ExternalSecrets grouped under this resource.
    pub affected: usize,
    /// The known reason code, if the object gave one.
    pub reason: Option<ProblemReason>,
    /// When this was last known to start, if the object says.
    ///
    /// For a crash loop or OOM kill, the latest termination, so it moves on each restart. For a
    /// node, Job or Deployment, the last transition of its condition. For an autoscaler, when its
    /// failure or its stay at its maximum started, as far as its conditions and earlier passes
    /// tell. For a stuck Pending pod, its creation. Image pull failures and StatefulSet or
    /// DaemonSet shortfalls have no time in their status, so this is `None`. Never part of the
    /// identity.
    pub since: Option<Timestamp>,
    /// What the object says beyond the reason, for [`Problem::description`]. Never part of the
    /// identity.
    pub detail: Option<ProblemDetail>,
}

/// What a problem's object says beyond its reason, shown after its summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProblemDetail {
    /// The limit a NodePool has reached.
    Limit(ResourceLimit),
    /// The failing condition's message, reduced as [`SafeErrorText::server`] does.
    Message(SafeErrorText),
}

impl ProblemDetail {
    /// The message of a failing condition, if it has one worth showing.
    pub(crate) fn message(message: Option<&str>) -> Option<Self> {
        let message = message.map(str::trim).filter(|m| !m.is_empty())?;
        let reduced = SafeErrorText::server(message);
        (!reduced.as_str().trim().is_empty()).then_some(Self::Message(reduced))
    }
}

/// One of a NodePool's `spec.limits` that what it has provisioned has reached, as Karpenter
/// writes them: `cpu`, `96` of `96`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceLimit {
    pub resource: String,
    pub used: String,
    pub limit: String,
}

/// The longest resource name a [`ResourceLimit`] keeps: a qualified name's 63-character name
/// part, a slash and its 253-character prefix.
const MOST_RESOURCE_CHARS: usize = 317;
/// The longest quantity a [`ResourceLimit`] keeps; any real one is far shorter.
const MOST_QUANTITY_CHARS: usize = 32;

impl ResourceLimit {
    /// The limit, if each part reads as a resource name and quantities: anything else is not
    /// shown.
    pub(crate) fn new(resource: &str, used: &str, limit: &str) -> Option<Self> {
        let named = resource.len() <= MOST_RESOURCE_CHARS
            && !resource.is_empty()
            && resource
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/'));
        let quantity = |text: &str| {
            text.len() <= MOST_QUANTITY_CHARS
                && !text.is_empty()
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
        };
        (named && quantity(used) && quantity(limit)).then(|| Self {
            resource: resource.to_owned(),
            used: used.to_owned(),
            limit: limit.to_owned(),
        })
    }
}

impl Problem {
    /// The namespace and controller of the workload this problem is part of: the workload
    /// itself, or the known controller of a pod or container.
    pub fn workload(&self) -> Option<(&str, ProblemOwner)> {
        match &self.id.subject {
            ProblemSubject::Workload {
                kind,
                namespace,
                name,
                ..
            } => Some((namespace, ProblemOwner::workload(*kind, name))),
            ProblemSubject::Pod { namespace, .. } | ProblemSubject::Container { namespace, .. } => {
                Some((namespace, self.owner.clone().filter(|_| self.owner_known)?))
            }
            _ => None,
        }
    }

    /// The kind of problem.
    pub fn kind(&self) -> ProblemKind {
        self.id.kind
    }

    /// How urgent the problem is.
    pub fn severity(&self) -> ProblemSeverity {
        self.id.kind.severity()
    }

    /// How long this id must stay present across passes before it is worth alerting on, when the
    /// object's status has no time to judge that from. The caller tracks when it first saw the id
    /// and must apply this: a DaemonSet placing a pod on a new node looks the same as one whose
    /// pod admission rejects, and only the hold-down tells them apart.
    pub fn hold_down(&self) -> Option<SignedDuration> {
        matches!(
            self.id.subject,
            ProblemSubject::Workload {
                kind: WorkloadKind::StatefulSet | WorkloadKind::DaemonSet,
                ..
            }
        )
        .then_some(WORKLOAD_HOLD_DOWN)
        .or(self.configured_hold_down)
    }

    /// Flint's description of the problem. Never contains server-supplied text.
    pub fn summary(&self) -> &'static str {
        summary_of(self.id.kind, self.reason)
    }

    /// [`Problem::summary`] with its [`ProblemDetail`]: "… — now at its cpu limit (96 of 96)",
    /// or the condition's message after the summary. For the window only: the detail
    /// is server text, reduced, so notifications and incidents keep the summary.
    pub fn description(&self) -> Cow<'static, str> {
        describe(self.summary(), self.detail.as_ref())
    }
}

/// What a summary says before a condition's message replaces it.
const SEE_CONDITIONS: &str = ": see its conditions";

/// [`Problem::description`] of a problem with `summary` and `detail`.
pub fn describe(summary: &'static str, detail: Option<&ProblemDetail>) -> Cow<'static, str> {
    match detail {
        None => summary.into(),
        // The wait is the pool's, over all of its limits: the one named is where it is now.
        Some(ProblemDetail::Limit(limit)) => format!(
            "{summary} \u{2014} now at its {} limit ({} of {})",
            limit.resource, limit.used, limit.limit
        )
        .into(),
        Some(ProblemDetail::Message(message)) => match summary.strip_suffix(SEE_CONDITIONS) {
            Some(head) => format!("{head}: {message}").into(),
            None => format!("{summary} \u{2014} {message}").into(),
        },
    }
}

/// [`Problem::summary`] of a problem of `kind` with `reason`.
pub(crate) fn summary_of(kind: ProblemKind, reason: Option<ProblemReason>) -> &'static str {
    use ProblemReason as R;
    match (kind, reason) {
        (ProblemKind::CrashLoop, Some(R::OomKilled)) => {
            "Container keeps restarting after running out of memory"
        }
        (ProblemKind::CrashLoop, _) => "Container keeps crashing and restarting",
        (ProblemKind::OomKilled, _) => "Container was recently killed for using too much memory",
        (ProblemKind::NodeNotReady, Some(R::NodeStatusUnknown)) => {
            "Node has stopped reporting its status"
        }
        (ProblemKind::NodeNotReady, _) => "Node is not ready",
        (ProblemKind::JobFailed, Some(R::BackoffLimitExceeded)) => {
            "Job failed after using up its retries"
        }
        (ProblemKind::JobFailed, Some(R::DeadlineExceeded)) => {
            "Job failed by running past its deadline"
        }
        (ProblemKind::JobFailed, Some(R::PodFailurePolicy)) => {
            "Job failed under its pod failure policy"
        }
        (ProblemKind::JobFailed, Some(R::FailedIndexes | R::MaxFailedIndexesExceeded)) => {
            "Indexed Job failed on some of its indexes"
        }
        (ProblemKind::JobFailed, _) => "Job failed",
        (ProblemKind::ImagePull, Some(R::InvalidImageName)) => "Container image name is invalid",
        (ProblemKind::ImagePull, Some(R::ErrImageNeverPull)) => {
            "Container image is missing and its pull policy forbids pulling it"
        }
        (ProblemKind::ImagePull, Some(R::SignatureValidationFailed)) => {
            "Container image failed signature validation"
        }
        (ProblemKind::ImagePull, _) => "Container image cannot be pulled",
        (ProblemKind::WorkloadShort, Some(R::ProgressDeadlineExceeded)) => {
            "Rollout stopped before reaching its desired replicas"
        }
        (ProblemKind::WorkloadShort, _) => "Workload has fewer ready replicas than desired",
        (ProblemKind::PodPending, _) => "Pod has been Pending longer than its threshold",
        (
            ProblemKind::Scaling(_, ScalingIssue::CannotScale),
            Some(R::FailedUpdateScale | R::ErrorScalingTarget),
        ) => "Autoscaler cannot change its target's replicas",
        (
            ProblemKind::Scaling(_, ScalingIssue::CannotScale),
            Some(
                R::FailedGetScale
                | R::InvalidSelector
                | R::AmbiguousSelector
                | R::ErrorGettingCurrentReplicas,
            ),
        ) => "Autoscaler cannot read its target",
        (ProblemKind::Scaling(_, ScalingIssue::CannotScale), Some(R::ScaledObjectCheckFailed)) => {
            "ScaledObject is not valid or its target does not exist"
        }
        (ProblemKind::Scaling(_, ScalingIssue::CannotScale), Some(R::TriggerError)) => {
            "Autoscaler cannot read its triggers"
        }
        (ProblemKind::Scaling(_, ScalingIssue::CannotScale), Some(R::FallbackExists)) => {
            "Autoscaler holds its fallback replicas because its triggers fail"
        }
        (
            ProblemKind::Scaling(_, ScalingIssue::CannotScale),
            Some(
                R::FailedGetResourceMetric
                | R::FailedGetContainerResourceMetric
                | R::FailedGetPodsMetric
                | R::FailedGetObjectMetric
                | R::FailedGetExternalMetric
                | R::InvalidMetricSourceType,
            ),
        ) => "Autoscaler cannot read its metrics",
        // Not ready, or its HPA failing, for a reason Flint does not know: KEDA's conditions
        // carry the detail.
        (ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale), None) => {
            "ScaledObject cannot scale: see its conditions"
        }
        (ProblemKind::Scaling(_, ScalingIssue::CannotScale), Some(R::NodeClassNotReady)) => {
            "NodePool cannot launch nodes: its NodeClass is not ready"
        }
        (ProblemKind::Scaling(_, ScalingIssue::CannotScale), Some(R::NodePoolValidationFailed)) => {
            "NodePool cannot launch nodes: it failed validation"
        }
        (
            ProblemKind::Scaling(_, ScalingIssue::CannotScale),
            Some(R::NodeRegistrationUnhealthy),
        ) => "NodePool's nodes keep failing to launch or join the cluster",
        (ProblemKind::Scaling(_, ScalingIssue::CannotScale), Some(R::NodeClaimNotInitialized)) => {
            "NodeClaim's node joined but has not finished initializing"
        }
        (
            ProblemKind::Scaling(_, ScalingIssue::CannotScale),
            Some(R::MultipleNodesFound | R::NodeClaimNotRegistered),
        ) => "NodeClaim's node failed to register",
        (ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::CannotScale), None) => {
            "NodePool is not ready: see its conditions"
        }
        (ProblemKind::Scaling(_, ScalingIssue::CannotScale), _) => "Autoscaler cannot scale",
        (ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::AtMaximum), _) => {
            "NodePool has been at one of its resource limits for longer than its threshold"
        }
        (ProblemKind::Scaling(_, ScalingIssue::AtMaximum), _) => {
            "Autoscaler has wanted more than its maximum for longer than its threshold"
        }
        (ProblemKind::ExternalSecrets(_, issue), _) => issue.summary(),
        (ProblemKind::HelmRelease(issue), _) => issue.summary(),
        (ProblemKind::GitOps(_, issue), _) => issue.summary(),
    }
}

/// `text` as one of [`Problem::summary`]'s own descriptions, if it is one.
pub(crate) fn known_summary(text: &str) -> Option<&'static str> {
    ProblemKind::ALL.into_iter().find_map(|kind| {
        std::iter::once(None)
            .chain(ProblemReason::ALL.map(Some))
            .map(|reason| summary_of(kind, reason))
            .find(|summary| *summary == text)
    })
}

/// Classifies objects of one cluster at one moment.
#[derive(Clone, Debug)]
pub struct Classifier {
    cluster: Arc<str>,
    now: Timestamp,
    pending_after: SignedDuration,
    helm_pending_after: SignedDuration,
    gitops_after: SignedDuration,
    at_limit_after: SignedDuration,
}

impl Classifier {
    /// A classifier for `cluster`, which is only copied into results, judging ages against `now`.
    /// A pod counts as stuck Pending, and an autoscaler as at its limit, after the default
    /// waits.
    pub fn new(cluster: impl Into<Arc<str>>, now: Timestamp) -> Self {
        Self {
            cluster: cluster.into(),
            now,
            pending_after: SignedDuration::ZERO,
            helm_pending_after: SignedDuration::ZERO,
            gitops_after: SignedDuration::ZERO,
            at_limit_after: SignedDuration::ZERO,
        }
        .with_waits(ProblemWaits::default())
    }

    /// This classifier with a pod counting as stuck once Pending for longer than `seconds`.
    #[must_use]
    pub fn with_pending_after(mut self, seconds: u32) -> Self {
        self.pending_after = SignedDuration::from_secs(seconds.into());
        self
    }

    /// This classifier with an autoscaler counting as at its limit once there for longer than
    /// `seconds`.
    #[must_use]
    pub fn with_at_limit_after(mut self, seconds: u32) -> Self {
        self.at_limit_after = SignedDuration::from_secs(seconds.into());
        self
    }

    /// This classifier with every wait of `waits`.
    #[must_use]
    pub fn with_waits(mut self, waits: ProblemWaits) -> Self {
        self.helm_pending_after = SignedDuration::from_secs(waits.helm_pending_after.into());
        self.gitops_after = SignedDuration::from_secs(waits.gitops_after.into());
        self.with_pending_after(waits.pending_after)
            .with_at_limit_after(waits.at_limit_after)
    }

    /// The problems of every pod during a ReplicaSet outage. Test-only, so production code has to
    /// choose an index.
    #[cfg(test)]
    pub(crate) fn pods<'a>(&self, pods: impl IntoIterator<Item = &'a Pod>) -> Vec<Problem> {
        self.pods_with_replica_sets(pods, &ReplicaSetIndex::unavailable())
    }

    /// The problems of every pod, in order, resolving owners through `replica_sets`.
    pub fn pods_with_replica_sets<'a>(
        &self,
        pods: impl IntoIterator<Item = &'a Pod>,
        replica_sets: &ReplicaSetIndex<'_>,
    ) -> Vec<Problem> {
        let mut out = Vec::new();
        for pod in pods {
            self.pod_with_replica_sets(pod, replica_sets, &mut out);
        }
        out
    }

    /// Appends the problems of one pod, at most one per container, resolving its owner through
    /// `replica_sets`.
    ///
    /// A deleting or succeeded pod has none. A failed pod will not restart, so it can only report
    /// an OOM kill that ended its final run. The same holds for ephemeral containers, which are
    /// never restarted, so a debug container with a mistyped image does not mark its pod.
    pub fn pod_with_replica_sets(
        &self,
        pod: &Pod,
        replica_sets: &ReplicaSetIndex<'_>,
        out: &mut Vec<Problem>,
    ) {
        let meta = &pod.metadata;
        let (Some(name), Some(status), None) = (&meta.name, &pod.status, &meta.deletion_timestamp)
        else {
            return;
        };
        let phase = status.phase.as_deref();
        if phase == Some("Succeeded") {
            return;
        }
        let finished = phase == Some("Failed");
        let found_before = out.len();
        let pull_grace = meta
            .creation_timestamp
            .as_ref()
            .is_some_and(|created| self.within(created.0, IMAGE_PULL_GRACE));
        let init = status.init_container_statuses.iter().flatten();
        let restartable = init
            .chain(status.container_statuses.iter().flatten())
            .map(|container| (container, finished));
        let ephemeral = status
            .ephemeral_container_statuses
            .iter()
            .flatten()
            .map(|container| (container, true));
        for (container, final_run) in restartable.chain(ephemeral) {
            let Some((kind, reason, since)) =
                self.container(container, pod.spec.as_ref(), final_run, pull_grace)
            else {
                continue;
            };
            let subject = ProblemSubject::Container {
                namespace: meta.namespace.clone().unwrap_or_default(),
                pod: name.clone(),
                pod_uid: meta.uid.clone(),
                container: container.name.clone(),
            };
            let (owner, owner_known) = replica_sets.resolve(meta);
            let problem = self.problem(kind, subject, owner, reason, since);
            out.push(Problem {
                owner_known,
                ..problem
            });
        }
        // A container's own problem says more, and one failure is not counted twice.
        if phase == Some("Pending") && out.len() == found_before {
            let created = meta.creation_timestamp.as_ref().map(|created| created.0);
            if let Some(since) =
                created.filter(|c| self.now.duration_since(*c) > self.pending_after)
            {
                let subject = ProblemSubject::Pod {
                    namespace: meta.namespace.clone().unwrap_or_default(),
                    name: name.clone(),
                    uid: meta.uid.clone(),
                };
                let (owner, owner_known) = replica_sets.resolve(meta);
                let problem =
                    self.problem(ProblemKind::PodPending, subject, owner, None, Some(since));
                out.push(Problem {
                    owner_known,
                    ..problem
                });
            }
        }
    }

    /// The problem of one node, if it has been not ready past both grace periods.
    ///
    /// A node with no `Ready` condition counts as not ready once it is past joining.
    pub fn node(&self, node: &Node) -> Option<Problem> {
        let meta = &node.metadata;
        let name = meta.name.as_ref()?;
        if meta.deletion_timestamp.is_some() {
            return None;
        }
        let conditions = node.status.as_ref()?.conditions.iter().flatten();
        let ready = conditions.into_iter().find(|c| c.type_ == "Ready");
        if ready.is_some_and(|c| c.status == "True") {
            return None;
        }
        if meta
            .creation_timestamp
            .as_ref()
            .is_some_and(|created| self.within(created.0, NODE_JOIN_GRACE))
        {
            return None;
        }
        let since = ready.and_then(|c| time(&c.last_transition_time));
        if since.is_some_and(|since| self.within(since, NODE_NOT_READY_GRACE)) {
            return None;
        }
        let subject = ProblemSubject::Node {
            name: name.clone(),
            uid: meta.uid.clone(),
        };
        let reason = ProblemReason::of_node(ready.and_then(|c| c.reason.as_deref()));
        Some(self.problem(ProblemKind::NodeNotReady, subject, None, reason, since))
    }

    /// The problem of one Job, if it has finished as failed.
    ///
    /// Only the terminal `Failed` condition counts: `FailureTarget` means the Job is still
    /// stopping its pods.
    pub fn job(&self, job: &Job) -> Option<Problem> {
        let meta = &job.metadata;
        let name = meta.name.as_ref()?;
        if meta.deletion_timestamp.is_some() {
            return None;
        }
        let conditions = job.status.as_ref()?.conditions.as_ref()?;
        let failed = conditions
            .iter()
            .find(|c| c.type_ == "Failed" && c.status == "True")?;
        let subject = ProblemSubject::Job {
            namespace: meta.namespace.clone().unwrap_or_default(),
            name: name.clone(),
            uid: meta.uid.clone(),
        };
        let reason = ProblemReason::of_job(failed.reason.as_deref());
        let since = time(&failed.last_transition_time);
        let owner = ProblemOwner::of_meta(meta, None);
        Some(self.problem(ProblemKind::JobFailed, subject, owner, reason, since))
    }

    /// The problem of one Deployment, if it has settled short of its replicas.
    ///
    /// A paused Deployment is left alone. While a rollout or scale-up is moving, the controller's
    /// own progress deadline decides, and a rollout past it is reported until its new replicas
    /// have replaced the old ones, even while old pods keep every replica available. Once
    /// settled, `Available=False` must outlast [`DEPLOYMENT_UNAVAILABLE_GRACE`]; a shortfall
    /// within the update strategy's `maxUnavailable` keeps `Available=True` and is not reported.
    pub fn deployment(&self, deployment: &Deployment) -> Option<Problem> {
        let meta = &deployment.metadata;
        let spec = &deployment.spec;
        let status = deployment.status.as_ref()?;
        let desired = spec.replicas.unwrap_or(DEFAULT_REPLICAS);
        if spec.paused == Some(true)
            || !self.may_be_short(meta, desired, status.observed_generation)
        {
            return None;
        }
        let available = status.available_replicas.unwrap_or(0);
        let updated = status.updated_replicas.unwrap_or(0);
        let caught_up =
            available >= desired && updated >= desired && status.replicas.unwrap_or(0) <= updated;
        let conditions = status.conditions.as_deref().unwrap_or_default();
        let condition = |type_: &str| {
            conditions
                .iter()
                .find(|c| c.type_.as_deref() == Some(type_))
        };
        let progressing = condition("Progressing");
        if let Some(stalled) = progressing.filter(|c| {
            !caught_up
                && c.status.as_deref() == Some("False")
                && c.reason.as_deref() == Some(PROGRESS_DEADLINE_EXCEEDED)
        }) {
            let since = time(&stalled.last_transition_time);
            let reason = Some(ProblemReason::ProgressDeadlineExceeded);
            return self.workload(WorkloadKind::Deployment, meta, reason, since);
        }
        if available >= desired {
            return None;
        }
        let moving = match progressing {
            // `False` is a stop, such as a quota refusing new pods, so it has settled too.
            Some(c) => {
                c.status.as_deref() != Some("False")
                    && c.reason.as_deref() != Some("NewReplicaSetAvailable")
            }
            // With the progress deadline disabled there is no condition to read.
            None => updated < desired,
        };
        if moving {
            return None;
        }
        let unavailable =
            condition("Available").filter(|c| c.status.as_deref() == Some("False"))?;
        let since = time(&unavailable.last_transition_time);
        if since.is_some_and(|since| self.within(since, DEPLOYMENT_UNAVAILABLE_GRACE)) {
            return None;
        }
        let reason = ProblemReason::of_deployment_available(unavailable.reason.as_deref());
        self.workload(WorkloadKind::Deployment, meta, reason, since)
    }

    /// The problem of one StatefulSet, if it has settled short of ready replicas.
    ///
    /// Readiness is compared rather than availability, which older API servers omit.
    ///
    /// A missing pod counts unless an ordered scale-up is waiting for an existing pod to become
    /// ready. With every existing pod ready the controller creates the next one at once, so a
    /// gap that lasts means it cannot, as under a pod quota. [`Problem::hold_down`] covers the
    /// moment between two creations.
    pub fn stateful_set(&self, set: &StatefulSet) -> Option<Problem> {
        let meta = &set.metadata;
        let spec = &set.spec;
        let status = set.status.as_ref()?;
        let desired = spec.replicas.unwrap_or(DEFAULT_REPLICAS);
        let ready = status.ready_replicas.unwrap_or(0);
        let ordered = spec.pod_management_policy.as_deref() != Some(PARALLEL);
        if !self.may_be_short(meta, desired, status.observed_generation)
            || ready >= desired
            || (ordered && status.replicas < desired && ready < status.replicas)
            || is_rolling_out(spec, status, desired)
        {
            return None;
        }
        self.workload(WorkloadKind::StatefulSet, meta, None, None)
    }

    /// The problem of one DaemonSet, if it has settled short of ready pods.
    ///
    /// A rolling update is not reported. Neither is a set whose pods lag the template while some
    /// nodes have none, since `OnDelete` or a rollout may be the cause.
    ///
    /// A missing pod is reported when every existing pod is on the current revision. A normal
    /// placement on a new node has the same status as one admission keeps rejecting, so callers
    /// must apply [`Problem::hold_down`] before alerting on it.
    pub fn daemon_set(&self, set: &DaemonSet) -> Option<Problem> {
        let meta = &set.metadata;
        let status = set.status.as_ref()?;
        let desired = status.desired_number_scheduled;
        let current = status.current_number_scheduled;
        let updated = status.updated_number_scheduled.unwrap_or(0);
        let on_delete = set
            .spec
            .update_strategy
            .as_ref()
            .is_some_and(|strategy| strategy.type_.as_deref() == Some(ON_DELETE));
        if !self.may_be_short(meta, desired, status.observed_generation)
            || status.number_ready >= desired
            || (current < desired && updated < current)
            || (current >= desired && !on_delete && updated < desired)
        {
            return None;
        }
        self.workload(WorkloadKind::DaemonSet, meta, None, None)
    }

    /// The problems of every HorizontalPodAutoscaler of a complete list, given the other
    /// problems of the same pass, and `history` brought up to date.
    ///
    /// An autoscaler that cannot read its metrics while its target workload already has a
    /// problem is left out: unready or failing pods report no metrics, and the workload's own
    /// problem says more. It still counts in `history`, so it is reported at once if the
    /// workload recovers and the autoscaler still cannot read its metrics.
    pub fn hpas<'a>(
        &self,
        hpas: impl IntoIterator<Item = &'a HorizontalPodAutoscaler>,
        others: &[Problem],
        history: &mut ScalerHistory,
    ) -> Vec<Problem> {
        let troubled: HashSet<(&str, ProblemOwner)> =
            others.iter().filter_map(Problem::workload).collect();
        let found = hpas
            .into_iter()
            .filter_map(|hpa| {
                let problem = self.hpa_seen(hpa, history)?;
                let metrics = problem.reason.is_some_and(ProblemReason::is_metric_read);
                let target = hpa_target(hpa);
                (!metrics || target.is_none_or(|target| !troubled.contains(&target)))
                    .then_some(problem)
            })
            .collect();
        history.forget_unseen(self.now);
        found
    }

    /// The problem of one HorizontalPodAutoscaler judged from this object alone, as if Flint
    /// had never seen it before. Test-only, so production code has to keep a [`ScalerHistory`].
    #[cfg(test)]
    pub fn hpa(&self, hpa: &HorizontalPodAutoscaler) -> Option<Problem> {
        self.hpa_seen(hpa, &mut ScalerHistory::default())
    }

    /// The problem of one HorizontalPodAutoscaler, if it cannot scale or has wanted more than its
    /// maximum for longer than the at-limit wait. `history` holds what earlier passes saw of it.
    ///
    /// Cannot scale is `AbleToScale=False` or `ScalingActive=False` for longer than
    /// [`SCALER_CANNOT_SCALE_GRACE`], counted from the oldest failing condition, or from when
    /// `history` first saw the failure if that is earlier: the controller sets `AbleToScale` back
    /// to True before each attempt to change the scale, so a write that keeps failing gets a new
    /// transition time every reconcile. A failure counts as over only once it has stayed away
    /// for a whole grace. `ScalingActive=False` with reason `ScalingDisabled` means its target
    /// was scaled to zero on purpose, which turns the autoscaler off and is no problem.
    ///
    /// At its maximum is `ScalingLimited=True` with reason `TooManyReplicas`, since its last
    /// transition, or since the pass after `history` last saw another reason: the controller
    /// keeps the transition time when only the reason changes, from `TooFewReplicas` say. An
    /// autoscaler whose minimum equals its maximum is never at its maximum: it cannot scale by
    /// design. Cannot scale comes first, so one autoscaler has one problem.
    pub fn hpa_seen(
        &self,
        hpa: &HorizontalPodAutoscaler,
        history: &mut ScalerHistory,
    ) -> Option<Problem> {
        let meta = &hpa.metadata;
        if meta.deletion_timestamp.is_some() {
            return None;
        }
        let conditions = hpa
            .status
            .as_ref()?
            .conditions
            .as_deref()
            .unwrap_or_default();
        let condition = |type_: &str| conditions.iter().find(|c| c.type_ == type_);
        let created = time(&meta.creation_timestamp);
        // The longest-standing failure decides.
        let stuck = [condition(ABLE_TO_SCALE), condition(SCALING_ACTIVE)]
            .into_iter()
            .flatten()
            .filter(|c| c.status == "False" && !is_scaling_disabled(c))
            .map(|c| (time(&c.last_transition_time).or(created), c))
            .min_by_key(|(since, _)| since.unwrap_or(self.now));
        let disabled = condition(SCALING_ACTIVE).is_some_and(is_scaling_disabled);
        let min = hpa.spec.min_replicas.unwrap_or(DEFAULT_REPLICAS);
        let limited = condition(SCALING_LIMITED)
            .filter(|c| c.status == "True" && c.reason.as_deref() == Some(TOO_MANY_REPLICAS))
            .filter(|_| !disabled && min < hpa.spec.max_replicas);

        let subject = scaler_subject(Scaler::Hpa, meta)?;
        let seen = history.seen.entry(subject).or_default();
        seen.at = Some(self.now);
        let failing = seen.failing(stuck.map(|(since, _)| since.unwrap_or(self.now)), self);
        let at_max = seen.at_maximum(limited.map(|c| time(&c.last_transition_time)), self.now);

        if let Some(since) = failing {
            if self.within(since, SCALER_CANNOT_SCALE_GRACE) {
                return None;
            }
            let reason = stuck.and_then(|(_, c)| ProblemReason::of_hpa(c.reason.as_deref()));
            return self.scaler(
                Scaler::Hpa,
                ScalingIssue::CannotScale,
                meta,
                reason,
                Some(since),
            );
        }
        let since = at_max.filter(|since| !self.within(*since, self.at_limit_after))?;
        let reason = Some(ProblemReason::TooManyReplicas);
        self.scaler(
            Scaler::Hpa,
            ScalingIssue::AtMaximum,
            meta,
            reason,
            Some(since),
        )
    }

    fn scaler(
        &self,
        scaler: Scaler,
        issue: ScalingIssue,
        meta: &ObjectMeta,
        reason: Option<ProblemReason>,
        since: Option<Timestamp>,
    ) -> Option<Problem> {
        let subject = scaler_subject(scaler, meta)?;
        let kind = ProblemKind::Scaling(scaler, issue);
        Some(self.problem(kind, subject, None, reason, since))
    }

    /// Whether a workload's status can be judged at all: it is not deleting, wants replicas, is
    /// past its first start, and its controller has seen the latest spec.
    fn may_be_short(&self, meta: &ObjectMeta, desired: i32, observed: Option<i64>) -> bool {
        let starting = meta
            .creation_timestamp
            .as_ref()
            .is_some_and(|created| self.within(created.0, WORKLOAD_START_GRACE));
        let current = meta
            .generation
            .is_none_or(|generation| observed.is_some_and(|seen| seen >= generation));
        desired > 0 && meta.deletion_timestamp.is_none() && !starting && current
    }

    fn workload(
        &self,
        kind: WorkloadKind,
        meta: &ObjectMeta,
        reason: Option<ProblemReason>,
        since: Option<Timestamp>,
    ) -> Option<Problem> {
        let name = meta.name.clone()?;
        let owner = Some(ProblemOwner::workload(kind, &name));
        let subject = ProblemSubject::Workload {
            kind,
            namespace: meta.namespace.clone().unwrap_or_default(),
            name,
            uid: meta.uid.clone(),
        };
        Some(self.problem(ProblemKind::WorkloadShort, subject, owner, reason, since))
    }

    /// An image pull failure is the container's current state, so it comes before an OOM kill
    /// from an earlier run. A crash loop takes precedence over an OOM kill, so one failure is not
    /// counted twice.
    ///
    /// `final_run` means the container will not run again, so only its current state counts.
    /// `pull_grace` holds back image pull failures that are still likely to clear.
    fn container(
        &self,
        status: &ContainerStatus,
        spec: Option<&PodSpec>,
        final_run: bool,
        pull_grace: bool,
    ) -> Option<(ProblemKind, Option<ProblemReason>, Option<Timestamp>)> {
        if !final_run {
            let waiting = status.state.as_ref().and_then(|s| s.waiting.as_ref());
            let pull = waiting.and_then(|w| ProblemReason::of_image_pull(w.reason.as_deref()));
            if let Some(reason) =
                pull.filter(|r| !pull_grace || *r == ProblemReason::InvalidImageName)
            {
                return Some((ProblemKind::ImagePull, Some(reason), None));
            }
        }
        let current = status.state.as_ref().and_then(|s| s.terminated.as_ref());
        let previous = status
            .last_state
            .as_ref()
            .and_then(|s| s.terminated.as_ref());
        let latest = current.or(previous);
        if !final_run && self.is_crash_looping(status, spec, current, previous) {
            let reason = if latest.is_some_and(is_oom) {
                ProblemReason::OomKilled
            } else {
                ProblemReason::CrashLoopBackOff
            };
            let since = latest.and_then(|t| time(&t.finished_at));
            return Some((ProblemKind::CrashLoop, Some(reason), since));
        }
        // The last state of a final run is an earlier attempt, not what ended it.
        let last_run = if final_run { current } else { latest };
        let oom = last_run.filter(|t| is_oom(t))?;
        let since = time(&oom.finished_at).filter(|t| self.within(*t, OOM_RECENT_WINDOW))?;
        Some((
            ProblemKind::OomKilled,
            Some(ProblemReason::OomKilled),
            Some(since),
        ))
    }

    fn is_crash_looping(
        &self,
        status: &ContainerStatus,
        spec: Option<&PodSpec>,
        current: Option<&ContainerStateTerminated>,
        previous: Option<&ContainerStateTerminated>,
    ) -> bool {
        if status.restart_count < CRASH_LOOP_MIN_RESTARTS {
            return false;
        }
        let Some(state) = &status.state else {
            return false;
        };
        if let Some(waiting) = &state.waiting {
            // The kubelet's own verdict, unless the run before it was long enough to be healthy.
            return waiting.reason.as_deref() == Some("CrashLoopBackOff")
                && !previous.is_some_and(|t| ran_for(t).is_some_and(is_stable));
        }
        if let Some(running) = &state.running {
            // Between back-offs: still looping until this run outlasts the stable period, as
            // long as it follows directly from a short run.
            let Some(started) = time(&running.started_at) else {
                return false;
            };
            return self.within(started, CRASH_LOOP_STABLE_AFTER)
                && previous.is_some_and(|t| is_short_run_before(t, started));
        }
        // Just exited, before the kubelet reports the back-off. Only a loop if it follows another
        // short run, so a single failure is not one, and if it will restart.
        current.is_some_and(|t| {
            t.exit_code != 0
                && ran_for(t).is_some_and(|d| !is_stable(d))
                && time(&t.started_at).is_some_and(|started| {
                    previous.is_some_and(|p| is_short_run_before(p, started))
                })
                && spec.is_some_and(|spec| restarts_on_failure(spec, &status.name, t.exit_code))
        })
    }

    fn problem(
        &self,
        kind: ProblemKind,
        subject: ProblemSubject,
        owner: Option<ProblemOwner>,
        reason: Option<ProblemReason>,
        since: Option<Timestamp>,
    ) -> Problem {
        Problem {
            id: ProblemId {
                cluster: Arc::clone(&self.cluster),
                kind,
                subject,
            },
            owner,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason,
            since,
            detail: None,
        }
    }

    /// Whether `then` is less than `window` ago. A time ahead of `now` (clock skew) counts.
    fn within(&self, then: Timestamp, window: SignedDuration) -> bool {
        self.now.duration_since(then) < window
    }
}

/// The waits, in seconds, after which a lasting state becomes a problem. Settings sets each, with
/// per-cluster overrides, and a running feed takes a change without restarting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProblemWaits {
    /// How long a pod may stay Pending.
    pub pending_after: u32,
    /// How long a Helm release may stay pending.
    pub helm_pending_after: u32,
    /// Seconds of continuous drift or suspension.
    pub gitops_after: u32,
    /// How long an autoscaler may stay at its limit.
    pub at_limit_after: u32,
}

impl Default for ProblemWaits {
    fn default() -> Self {
        Self::of(&crate::thresholds::Thresholds::default())
    }
}

impl ProblemWaits {
    /// The waits `thresholds` set.
    pub fn of(thresholds: &crate::thresholds::Thresholds) -> Self {
        Self {
            helm_pending_after: thresholds.get(ThresholdMetric::PendingHelmSeconds),
            gitops_after: thresholds.get(ThresholdMetric::GitOpsSeconds),
            pending_after: thresholds.get(ThresholdMetric::PendingPodSeconds),
            at_limit_after: thresholds.get(ThresholdMetric::AtLimitSeconds),
        }
    }
}

/// What a feed has seen of each autoscaler across its passes. A failing condition rewritten on
/// every reconcile, or a reason changed under an old transition time, is judged by this.
///
/// Keep one per feed, pass it to every [`Classifier::hpa_seen`] of a pass, then call
/// [`Self::forget_unseen`] with that pass's time once the whole list was read.
#[derive(Debug, Default)]
pub struct ScalerHistory {
    seen: HashMap<ProblemSubject, ScalerSeen>,
}

impl ScalerHistory {
    /// Forgets every autoscaler the pass at `now` did not see, as deleted.
    pub fn forget_unseen(&mut self, now: Timestamp) {
        self.seen.retain(|_, seen| seen.at == Some(now));
    }

    /// Forgets when each autoscaler reached its maximum, for a pass that could not read them:
    /// what happened meanwhile is not known, so a maximum seen again starts its wait anew. A
    /// failure keeps its start, which the objects' conditions say again.
    pub fn restart_maximum_clocks(&mut self) {
        for seen in self.seen.values_mut() {
            seen.at_maximum_since = None;
            seen.below_maximum_at = None;
        }
    }

    /// How many autoscalers it remembers.
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether it remembers no autoscaler.
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

/// What the passes saw of one autoscaler.
#[derive(Debug, Default)]
struct ScalerSeen {
    /// The pass that last saw it.
    at: Option<Timestamp>,
    /// When its current failure started.
    failing_since: Option<Timestamp>,
    /// The first pass since `failing_since` that saw it without a failure.
    recovered_at: Option<Timestamp>,
    /// When it reached its maximum.
    at_maximum_since: Option<Timestamp>,
    /// The last pass that saw it not at its maximum.
    below_maximum_at: Option<Timestamp>,
    /// A Karpenter NodePool: the last pass that saw one of its NodeClaims joining.
    launching_at: Option<Timestamp>,
}

impl ScalerSeen {
    /// When the failure seen now started, given when its oldest failing condition says.
    ///
    /// A failure is over once it has stayed away for a whole [`SCALER_CANNOT_SCALE_GRACE`]: a
    /// new one after that starts its own grace, and one after a shorter recovery goes on from the
    /// first. That holds whether or not a pass ran while the recovery was a grace old.
    fn failing(&mut self, now: Option<Timestamp>, classifier: &Classifier) -> Option<Timestamp> {
        let over = |back: Timestamp| !classifier.within(back, SCALER_CANNOT_SCALE_GRACE);
        let Some(since) = now else {
            // Nothing to recover from.
            self.failing_since?;
            let back = *self.recovered_at.get_or_insert(classifier.now);
            if over(back) {
                self.failing_since = None;
                self.recovered_at = None;
            }
            return None;
        };
        if self.recovered_at.take().is_some_and(over) {
            self.failing_since = None;
        }
        let since = self.failing_since.map_or(since, |first| first.min(since));
        self.failing_since = Some(since);
        Some(since)
    }

    /// When it reached its maximum, if `limited` says it is there now with the transition time
    /// of its condition. The pass at `at` is the first to see it there if nothing says earlier.
    fn at_maximum(
        &mut self,
        limited: Option<Option<Timestamp>>,
        at: Timestamp,
    ) -> Option<Timestamp> {
        let Some(transition) = limited else {
            self.at_maximum_since = None;
            self.below_maximum_at = Some(at);
            return None;
        };
        let since =
            self.at_maximum_since
                .unwrap_or_else(|| match (transition, self.below_maximum_at) {
                    (Some(transition), Some(below)) => transition.max(below),
                    (Some(transition), None) => transition,
                    (None, _) => at,
                });
        self.at_maximum_since = Some(since);
        Some(since)
    }
}

/// The namespace and workload an HPA scales.
fn hpa_target(hpa: &HorizontalPodAutoscaler) -> Option<(&str, ProblemOwner)> {
    let target = &hpa.spec.scale_target_ref;
    let owner = ProblemOwner {
        group: api_group(target.api_version.as_deref().unwrap_or_default()).to_owned(),
        kind: target.kind.clone(),
        name: target.name.clone(),
    };
    Some((hpa.metadata.namespace.as_deref()?, owner))
}

/// The subject of an autoscaler, which must have a name.
fn scaler_subject(scaler: Scaler, meta: &ObjectMeta) -> Option<ProblemSubject> {
    Some(ProblemSubject::Scaler {
        scaler,
        namespace: meta.namespace.clone().unwrap_or_default(),
        name: meta.name.clone()?,
        uid: meta.uid.clone(),
    })
}

/// Whether `condition` says the autoscaler is off because its target was scaled to zero.
fn is_scaling_disabled(condition: &HorizontalPodAutoscalerCondition) -> bool {
    condition.type_ == SCALING_ACTIVE
        && condition.status == "False"
        && condition.reason.as_deref() == Some(SCALING_DISABLED)
}

/// The owner reference marked as an object's controller.
fn controller_of(meta: &ObjectMeta) -> Option<&OwnerReference> {
    meta.owner_references
        .as_ref()?
        .iter()
        .find(|owner| owner.controller == Some(true))
}

/// The name of the Deployment controlling a ReplicaSet, if one does.
fn deployment_of(replica_set: &ObjectMeta) -> Option<&str> {
    controller_of(replica_set)
        .filter(|o| o.kind == "Deployment" && api_group(&o.api_version) == "apps")
        .map(|o| o.name.as_str())
}

/// The Kubernetes termination reason for an OOM kill.
const OOM_KILLED: &str = "OOMKilled";

/// The Deployment condition reason for a rollout that stopped making progress.
const PROGRESS_DEADLINE_EXCEEDED: &str = "ProgressDeadlineExceeded";

/// The HPA condition saying whether it can read and change its target's scale.
const ABLE_TO_SCALE: &str = "AbleToScale";

/// The HPA condition saying whether it can compute a scale from its metrics.
const SCALING_ACTIVE: &str = "ScalingActive";

/// The HPA condition saying whether its minimum or maximum held back the scale it wanted.
const SCALING_LIMITED: &str = "ScalingLimited";

/// The `ScalingActive` reason when the target was scaled to zero, which turns the HPA off.
const SCALING_DISABLED: &str = "ScalingDisabled";

/// The `ScalingLimited` reason when the HPA wanted more than its maximum.
const TOO_MANY_REPLICAS: &str = "TooManyReplicas";

/// The update strategy under which pods change only when something else deletes them.
const ON_DELETE: &str = "OnDelete";

/// The StatefulSet pod management policy that creates pods without waiting for earlier ones.
const PARALLEL: &str = "Parallel";

/// The API's default when a Deployment or StatefulSet does not set `replicas`.
const DEFAULT_REPLICAS: i32 = 1;

/// Whether a StatefulSet is still moving replicas to its update revision.
///
/// Without a partition, the controller makes the revisions equal only once every replica is
/// updated and ready, so differing revisions mean the rollout is still running. `OnDelete` never
/// moves replicas itself, and a partition holds the lower ordinals back for good, so its
/// revisions can differ indefinitely and only the replicas it will update are counted.
fn is_rolling_out(spec: &StatefulSetSpec, status: &StatefulSetStatus, desired: i32) -> bool {
    let strategy = spec.update_strategy.as_ref();
    if strategy.is_some_and(|s| s.type_.as_deref() == Some(ON_DELETE))
        || status.current_revision == status.update_revision
    {
        return false;
    }
    let partition = strategy
        .and_then(|s| s.rolling_update.as_ref())
        .and_then(|rolling| rolling.partition)
        .unwrap_or(0);
    partition <= 0 || status.updated_replicas.unwrap_or(0) < desired.saturating_sub(partition)
}

fn is_oom(terminated: &ContainerStateTerminated) -> bool {
    terminated.reason.as_deref() == Some(OOM_KILLED)
}

fn is_stable(ran: SignedDuration) -> bool {
    ran >= CRASH_LOOP_STABLE_AFTER
}

/// Whether `previous` was a short run and a start at `started` is the next attempt after it, not
/// a later recovery.
fn is_short_run_before(previous: &ContainerStateTerminated, started: Timestamp) -> bool {
    ran_for(previous).is_some_and(|ran| !is_stable(ran))
        && time(&previous.finished_at)
            .is_some_and(|finished| started.duration_since(finished) <= CRASH_LOOP_MAX_RESTART_GAP)
}

/// Whether the kubelet will restart container `name` after it exits with non-zero `exit_code`.
///
/// Rules apply in order and the first match decides; with none, the container's policy applies,
/// then the pod's, which defaults to `Always`. Anything unrecognised counts as no restart, so a
/// value from a newer API cannot raise a false alarm. Container names are unique within a pod,
/// and the search runs only for a container that has just failed.
fn restarts_on_failure(spec: &PodSpec, name: &str, exit_code: i32) -> bool {
    let init = spec.init_containers.iter().flatten();
    let Some(container) = spec.containers.iter().chain(init).find(|c| c.name == name) else {
        return false;
    };
    for rule in container.restart_policy_rules.iter().flatten() {
        let Some(codes) = &rule.exit_codes else {
            return false;
        };
        let listed = codes.values.iter().flatten().any(|code| *code == exit_code);
        let matched = match codes.operator.as_str() {
            "In" => listed,
            "NotIn" => !listed,
            _ => return false,
        };
        if matched {
            return matches!(rule.action.as_str(), "Restart" | "RestartAllContainers");
        }
    }
    let policy = container
        .restart_policy
        .as_deref()
        .or(spec.restart_policy.as_deref())
        .unwrap_or("Always");
    matches!(policy, "Always" | "OnFailure")
}

/// How long a finished run lasted, when both ends are known.
fn ran_for(terminated: &ContainerStateTerminated) -> Option<SignedDuration> {
    let started = time(&terminated.started_at)?;
    let finished = time(&terminated.finished_at)?;
    Some(finished.duration_since(started))
}

fn time(time: &Option<Time>) -> Option<Timestamp> {
    time.as_ref().map(|t| t.0)
}

mod karpenter;
mod keda;
pub use karpenter::{
    KarpenterCondition, NODE_CLAIM_INITIALIZE_GRACE, NodeClaim, NodeClaimStatus, NodePool,
    NodePoolSpec, NodePoolStatus, VERSION as KARPENTER_VERSION,
};
pub use keda::{ScaledObject, ScaledObjectCondition, ScaledObjectStatus};

#[cfg(test)]
#[path = "problems_tests.rs"]
mod tests;

mod external_secrets;
pub(crate) mod gitops;
mod helm;
pub use gitops::{GitOpsIssue, GitOpsKind};
pub use helm::HelmRecord;
pub(crate) use helm::KEPT_LABELS as HELM_KEPT_LABELS;
