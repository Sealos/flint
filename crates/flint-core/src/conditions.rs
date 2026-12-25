//! What a status condition says of its object's health, by its type, status and reason.
//!
//! One rule for the detail pane, which colours each condition, and for the problem detectors
//! that read KEDA's, HPAs' and Karpenter's conditions, so the two cannot disagree. A type Flint
//! does not know, and a type that reports a state rather than health (`Active`, `Paused`,
//! `Drifted`, `Suspended`), is neutral whatever its status: never drawn as fine or as failing
//! on a guess.

// module-tests: conditions_tests.rs

/// An HPA's condition saying whether it can change its target's scale.
pub(crate) const ABLE_TO_SCALE: &str = "AbleToScale";
/// An HPA's condition saying whether it can work out how many replicas it wants.
pub(crate) const SCALING_ACTIVE: &str = "ScalingActive";
/// An HPA's condition saying whether a bound holds back what it wants.
pub(crate) const SCALING_LIMITED: &str = "ScalingLimited";
/// The `ScalingActive` reason when the target was scaled to zero, which turns the HPA off.
pub(crate) const SCALING_DISABLED: &str = "ScalingDisabled";
/// The `ScalingLimited` reason when the HPA wanted more than its maximum.
pub(crate) const TOO_MANY_REPLICAS: &str = "TooManyReplicas";

/// Types whose `True` is healthy and whose `False` is a failure.
const GOOD_WHEN_TRUE: &[&str] = &[
    // Pods, workloads, nodes and definitions.
    "Ready",
    "Available",
    "Initialized",
    "ContainersReady",
    "PodScheduled",
    "Progressing",
    "Established",
    "NamesAccepted",
    // HPAs.
    ABLE_TO_SCALE,
    SCALING_ACTIVE,
    // Karpenter.
    "NodeClassReady",
    "ValidationSucceeded",
    "NodeRegistrationHealthy",
    "Launched",
    "Registered",
    "SubnetsReady",
    "SecurityGroupsReady",
    "AMIsReady",
    "InstanceProfileReady",
    // Flux, Argo and the Gateway API.
    "Healthy",
    "Synced",
    "Reconciled",
    "Released",
    "SourceVerified",
    "ArtifactInStorage",
    "Accepted",
    "Programmed",
    "ResolvedRefs",
];

/// Types whose `True` is a failure and whose `False` is healthy.
const BAD_WHEN_TRUE: &[&str] = &[
    "MemoryPressure",
    "DiskPressure",
    "PIDPressure",
    "NetworkUnavailable",
    "OutOfDisk",
    "Unschedulable",
    "Degraded",
    "Failing",
    "Failed",
    "FailureTarget",
    "ReplicaFailure",
    "Stalled",
    "ReconciliationFailed",
    "DisruptionTarget",
    // KEDA: a failing trigger made it hold its fallback replicas.
    "Fallback",
];

/// Types whose `True` is good news and whose `False` says nothing is wrong: a Job's outcome, and a
/// pod's sandbox, which is not there before the pod starts and after it finished. A pod that can't
/// get one has a failing `Ready` too.
const DONE_WHEN_TRUE: &[&str] = &[
    "Complete",
    "SuccessCriteriaMet",
    "PodReadyToStartContainers",
];

/// Why a pod whose containers all ended well is not ready.
const POD_COMPLETED: &str = "PodCompleted";

/// What a condition says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConditionHealth {
    Healthy,
    /// Holding something back, without being a failure: an HPA that wants more than its
    /// maximum.
    Warning,
    Failing,
    /// A state, an unknown type or an `Unknown` status: neither fine nor failing.
    Neutral,
}

/// What the condition `type_` with `status` and `reason` says.
pub fn condition_health(type_: &str, status: &str, reason: Option<&str>) -> ConditionHealth {
    use ConditionHealth::{Failing, Healthy, Neutral, Warning};
    let is = match status {
        "True" => true,
        "False" => false,
        _ => return Neutral,
    };
    if type_ == SCALING_LIMITED {
        return if is && reason == Some(TOO_MANY_REPLICAS) {
            Warning
        } else {
            Neutral
        };
    }
    if type_ == SCALING_ACTIVE && !is && reason == Some(SCALING_DISABLED) {
        return Neutral;
    }
    // A pod that finished its work is not ready, and nothing is wrong.
    if ["Ready", "ContainersReady"].contains(&type_) && !is && reason == Some(POD_COMPLETED) {
        return Neutral;
    }
    if GOOD_WHEN_TRUE.contains(&type_) {
        if is { Healthy } else { Failing }
    } else if BAD_WHEN_TRUE.contains(&type_) {
        if is { Failing } else { Healthy }
    } else if DONE_WHEN_TRUE.contains(&type_) && is {
        Healthy
    } else {
        Neutral
    }
}

#[cfg(test)]
#[path = "conditions_tests.rs"]
mod tests;
