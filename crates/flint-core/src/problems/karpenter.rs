//! Karpenter NodePools and NodeClaims as autoscaler problems (#935), from `karpenter.sh/v1`.
//!
//! A NodePool cannot scale when `Ready` is False (its NodeClass is not ready, or its validation
//! failed) or `NodeRegistrationHealthy` is False (Karpenter found the nodes it launches fail to
//! launch or register, which it says needs investigating), for longer than
//! [`SCALER_CANNOT_SCALE_GRACE`] from the oldest failing condition's transition.
//! `NodeRegistrationHealthy` stays False on a NodePool that has launched nothing since, so it
//! counts only while a NodeClaim of the pool that has not yet joined was seen in the last
//! [`LAUNCH_SEEN_WITHIN`].
//!
//! It sits at its limit once the resources it has provisioned reach one of its non-zero
//! `spec.limits` (used >= limit: a pool whose headroom is smaller than one node is not seen as
//! at its limit), for longer than the at-limit wait: Karpenter launches no node that would pass
//! a limit. A limit of zero stops a NodePool on purpose, and a static NodePool (`spec.replicas`)
//! does not autoscale, so neither is ever at its limit. Both are judged on their own, and the
//! one that has lasted longer is the NodePool's one problem (cannot scale on a tie).
//!
//! A NodeClaim is stuck when its node registered but has not finished initializing for longer
//! than [`NODE_CLAIM_INITIALIZE_GRACE`], or `Registered` is False: when Karpenter matched
//! several nodes to it, for longer than [`SCALER_CANNOT_SCALE_GRACE`], since waiting does not
//! fix it. Three states are left out on purpose:
//!
//! - Not launched or not registered yet. Karpenter deletes such a NodeClaim itself after five
//!   or fifteen minutes and launches another, so each would be a new problem; the NodePool's
//!   `NodeRegistrationHealthy` reports the pattern once instead.
//! - Not initialized because its node is not ready. That node's own problem says it.
//! - Drifted (`Drifted` True) or deleting. Karpenter replaces such a node at the pace its
//!   disruption budgets, `do-not-disrupt` annotations and PodDisruptionBudgets allow, and a slow
//!   one is usually one of those working as configured.
//!
//! A deleting NodePool has no problem either. Every condition here carries a transition time,
//! and the feed's [`ScalerHistory`] keeps a failure going across a condition that flaps.

// module-tests: karpenter_tests.rs

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use k8s_openapi::ClusterResourceScope;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};
use serde::{Deserialize, Serialize};

use crate::conditions::{ConditionHealth, condition_health};
use crate::metrics::quantity_nanos;

use super::{
    Classifier, NODE_JOIN_GRACE, Problem, ProblemDetail, ProblemKind, ProblemOwner, ProblemReason,
    ResourceLimit, SCALER_CANNOT_SCALE_GRACE, Scaler, ScalerHistory, ScalingIssue, api_group,
    scaler_subject, time,
};

/// Karpenter's API group.
pub(super) const GROUP: &str = "karpenter.sh";
/// The version of Karpenter's API that serves NodePools and NodeClaims.
pub const VERSION: &str = "v1";
/// The kind of a NodePool.
pub(super) const NODE_POOL: &str = "NodePool";
/// The plural resource name of NodePools.
pub(super) const NODE_POOLS: &str = "nodepools";
/// The kind of a NodeClaim.
pub(super) const NODE_CLAIM: &str = "NodeClaim";
/// The plural resource name of NodeClaims.
pub(super) const NODE_CLAIMS: &str = "nodeclaims";

/// How long a NodeClaim's registered node may take to initialize before it is reported: as long
/// as Flint gives a joining node.
pub const NODE_CLAIM_INITIALIZE_GRACE: SignedDuration = NODE_JOIN_GRACE;

/// How recently a NodePool must have had a NodeClaim on its way in for its
/// `NodeRegistrationHealthy` False to count. Longer than the fifteen minutes Karpenter gives a
/// NodeClaim to register, so a pool that keeps retrying is always within it.
pub const LAUNCH_SEEN_WITHIN: SignedDuration = SignedDuration::from_secs(30 * 60);

const READY: &str = "Ready";
const NODE_CLASS_READY: &str = "NodeClassReady";
const VALIDATION_SUCCEEDED: &str = "ValidationSucceeded";
const NODE_REGISTRATION_HEALTHY: &str = "NodeRegistrationHealthy";
const REGISTERED: &str = "Registered";
const INITIALIZED: &str = "Initialized";
const DRIFTED: &str = "Drifted";
/// The `Initialized` reason while the node is not ready, which the node's problem reports.
const NODE_NOT_READY: &str = "NodeNotReady";
/// The `Initialized` reason while Karpenter reboots the node.
const REBOOTING: &str = "Rebooting";
/// The `Registered` reason when several nodes match one NodeClaim.
const MULTIPLE_NODES_FOUND: &str = "MultipleNodesFound";

/// One of Karpenter's conditions.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KarpenterCondition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_time: Option<Time>,
}

/// A Karpenter NodePool, with only what problems read.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct NodePool {
    pub metadata: ObjectMeta,
    #[serde(default)]
    pub spec: NodePoolSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<NodePoolStatus>,
}

/// What problems read of a NodePool's spec.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct NodePoolSpec {
    /// The most of each resource its nodes may add up to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<BTreeMap<String, Quantity>>,
    /// Set on a static NodePool, which keeps this many nodes and does not autoscale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i64>,
}

/// What Karpenter reports of a NodePool.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct NodePoolStatus {
    /// What its nodes add up to now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<BTreeMap<String, Quantity>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<KarpenterCondition>>,
}

/// A Karpenter NodeClaim, with only what problems read: its metadata and its conditions.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct NodeClaim {
    pub metadata: ObjectMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<NodeClaimStatus>,
}

/// What Karpenter reports of a NodeClaim.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct NodeClaimStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<KarpenterCondition>>,
}

macro_rules! cluster_resource {
    ($type:ty, $kind:expr, $plural:expr) => {
        impl kube::Resource for $type {
            type DynamicType = ();
            type Scope = ClusterResourceScope;

            fn kind(_: &()) -> Cow<'_, str> {
                $kind.into()
            }

            fn group(_: &()) -> Cow<'_, str> {
                GROUP.into()
            }

            fn version(_: &()) -> Cow<'_, str> {
                VERSION.into()
            }

            fn plural(_: &()) -> Cow<'_, str> {
                $plural.into()
            }

            fn meta(&self) -> &ObjectMeta {
                &self.metadata
            }

            fn meta_mut(&mut self) -> &mut ObjectMeta {
                &mut self.metadata
            }
        }
    };
}

cluster_resource!(NodePool, NODE_POOL, NODE_POOLS);
cluster_resource!(NodeClaim, NODE_CLAIM, NODE_CLAIMS);

fn condition<'a>(
    conditions: Option<&'a Vec<KarpenterCondition>>,
    type_: &str,
) -> Option<&'a KarpenterCondition> {
    conditions?.iter().find(|c| c.type_ == type_)
}

impl NodePool {
    fn condition(&self, type_: &str) -> Option<&KarpenterCondition> {
        condition(self.status.as_ref()?.conditions.as_ref(), type_)
    }

    /// Why it cannot scale now, if it cannot, the message of the condition that says why, and
    /// since when its oldest failing condition says. `NodeRegistrationHealthy` counts only when
    /// `launching`: see [`LAUNCH_SEEN_WITHIN`].
    fn failure(&self, launching: bool) -> Option<Failure<'_>> {
        let failed = |type_: &str| {
            self.condition(type_).filter(|c| {
                condition_health(type_, &c.status, c.reason.as_deref()) == ConditionHealth::Failing
            })
        };
        let not_ready = failed(READY).map(|ready| {
            // The condition that names the cause says more than `Ready`, which only points at it.
            let (reason, told) = if let Some(class) = failed(NODE_CLASS_READY) {
                (Some(ProblemReason::NodeClassNotReady), class)
            } else if let Some(validation) = failed(VALIDATION_SUCCEEDED) {
                (Some(ProblemReason::NodePoolValidationFailed), validation)
            } else {
                (None, ready)
            };
            (reason, told, ready)
        });
        let unhealthy = failed(NODE_REGISTRATION_HEALTHY)
            .filter(|_| launching)
            .map(|c| (Some(ProblemReason::NodeRegistrationUnhealthy), c, c));
        let (reason, told, _) = not_ready.or(unhealthy)?;
        let since = [not_ready, unhealthy]
            .into_iter()
            .flatten()
            .filter_map(|(_, _, c)| time(&c.last_transition_time))
            .min();
        Some(Failure {
            reason,
            message: told.message.as_deref(),
            since,
        })
    }

    /// Whether what it has provisioned has reached one of its non-zero limits. A quantity Flint
    /// cannot read never counts.
    pub fn at_limit(&self) -> bool {
        self.limit_reached().is_some()
    }

    /// The first of its non-zero limits, by resource name, that what it has provisioned has
    /// reached, as `(resource, used, limit)` in Karpenter's own text.
    fn limit_reached(&self) -> Option<(&str, &str, &str)> {
        if self.spec.replicas.is_some() {
            return None;
        }
        let limits = self.spec.limits.as_ref()?;
        let used = self.status.as_ref()?.resources.as_ref()?;
        limits.iter().find_map(|(name, limit)| {
            let used = used.get(name)?;
            let limit_nanos = quantity_nanos(&limit.0).ok().filter(|limit| *limit > 0)?;
            let used_nanos = quantity_nanos(&used.0).ok()?;
            (used_nanos >= limit_nanos).then_some((
                name.as_str(),
                used.0.as_str(),
                limit.0.as_str(),
            ))
        })
    }

    /// The limit it has reached, as a problem shows it.
    fn limit_detail(&self) -> Option<ProblemDetail> {
        let (resource, used, limit) = self.limit_reached()?;
        ResourceLimit::new(resource, used, limit).map(ProblemDetail::Limit)
    }
}

/// Why a NodePool cannot scale: see [`NodePool::failure`].
#[derive(Clone, Copy, Debug)]
struct Failure<'a> {
    reason: Option<ProblemReason>,
    message: Option<&'a str>,
    since: Option<Timestamp>,
}

impl NodeClaim {
    fn condition(&self, type_: &str) -> Option<&KarpenterCondition> {
        condition(self.status.as_ref()?.conditions.as_ref(), type_)
    }

    /// Why it is stuck now, if it is, and since when: when it registered, or when Karpenter
    /// found several nodes for it. Without a time, its creation. A drifted one is being replaced.
    /// The message is that of the condition that says it is stuck.
    fn stuck(&self) -> Option<(ProblemReason, Option<&str>, Option<Timestamp>)> {
        if self
            .condition(DRIFTED)
            .is_some_and(|drifted| drifted.status == "True")
        {
            return None;
        }
        let registered = self.condition(REGISTERED)?;
        let created = time(&self.metadata.creation_timestamp);
        let since = time(&registered.last_transition_time).or(created);
        match registered.status.as_str() {
            "False" => {
                let reason = if registered.reason.as_deref() == Some(MULTIPLE_NODES_FOUND) {
                    ProblemReason::MultipleNodesFound
                } else {
                    ProblemReason::NodeClaimNotRegistered
                };
                Some((reason, registered.message.as_deref(), since))
            }
            "True" => {
                let initialized = self.condition(INITIALIZED);
                let waiting = initialized.is_none_or(|c| {
                    c.status != "True"
                        && !matches!(c.reason.as_deref(), Some(NODE_NOT_READY | REBOOTING))
                });
                let message = initialized.and_then(|c| c.message.as_deref());
                waiting.then_some((ProblemReason::NodeClaimNotInitialized, message, since))
            }
            _ => None,
        }
    }

    /// Whether its node has not finished joining yet: a launch still in progress.
    fn joining(&self) -> bool {
        self.metadata.deletion_timestamp.is_none()
            && self
                .condition(INITIALIZED)
                .is_none_or(|initialized| initialized.status != "True")
    }
}

impl Classifier {
    /// The problems of every NodePool of a complete list, and `history` brought up to date.
    /// `claims` is the complete list of NodeClaims, `None` when it cannot be read: a NodePool
    /// then keeps when it last had one joining.
    pub fn node_pools<'a>(
        &self,
        pools: impl IntoIterator<Item = &'a NodePool>,
        claims: Option<impl IntoIterator<Item = &'a NodeClaim>>,
        history: &mut ScalerHistory,
    ) -> Vec<Problem> {
        let joining: Option<HashSet<&str>> = claims.map(|claims| {
            claims
                .into_iter()
                .filter(|claim| claim.joining())
                .filter_map(|claim| node_pool_name(&claim.metadata))
                .collect()
        });
        let found = pools
            .into_iter()
            .filter_map(|pool| {
                let launching = joining.as_ref().map(|joining| {
                    pool.metadata
                        .name
                        .as_deref()
                        .is_some_and(|name| joining.contains(name))
                });
                self.node_pool_seen(pool, launching, history)
            })
            .collect();
        history.forget_unseen(self.now);
        found
    }

    /// The problem of one NodePool judged from this object alone, as if Flint had never seen
    /// it before, with a NodeClaim of it joining now. Test-only, so production code has to keep
    /// a [`ScalerHistory`].
    #[cfg(test)]
    pub fn node_pool(&self, pool: &NodePool) -> Option<Problem> {
        self.node_pool_seen(pool, Some(true), &mut ScalerHistory::default())
    }

    /// The problem of one NodePool, if it cannot scale for longer than
    /// [`SCALER_CANNOT_SCALE_GRACE`] or has sat at a limit for longer than the at-limit wait.
    /// `launching` says whether one of its NodeClaims is joining now, `None` if that cannot be
    /// read. `history` holds what earlier passes saw of it.
    pub fn node_pool_seen(
        &self,
        pool: &NodePool,
        launching: Option<bool>,
        history: &mut ScalerHistory,
    ) -> Option<Problem> {
        let meta = &pool.metadata;
        if meta.deletion_timestamp.is_some() {
            return None;
        }
        let subject = scaler_subject(Scaler::NodePool, meta)?;
        let seen = history.seen.entry(subject.clone()).or_default();
        seen.at = Some(self.now);
        if launching == Some(true) {
            seen.launching_at = Some(self.now);
        }
        let launched_lately = seen
            .launching_at
            .is_some_and(|at| self.within(at, LAUNCH_SEEN_WITHIN));
        let failure = pool.failure(launched_lately);
        let created = time(&meta.creation_timestamp);
        let failing = seen.failing(
            failure.map(|failure| failure.since.or(created).unwrap_or(self.now)),
            self,
        );
        // Karpenter says nothing of when a limit was reached: the first pass to see it decides.
        let at_limit = seen.at_maximum(pool.at_limit().then_some(None), self.now);

        // Each is judged on its own, so a fresh failure in its grace hides no older limit.
        let cannot_scale = failing.filter(|since| !self.within(*since, SCALER_CANNOT_SCALE_GRACE));
        let limited = at_limit.filter(|since| !self.within(*since, self.at_limit_after));
        let at_maximum = || {
            (
                ScalingIssue::AtMaximum,
                Some(ProblemReason::AtResourceLimit),
                pool.limit_detail(),
            )
        };
        let ((issue, reason, detail), since) = match (cannot_scale, limited) {
            (Some(failing), Some(limited)) if limited < failing => (at_maximum(), limited),
            (Some(failing), _) => (
                (
                    ScalingIssue::CannotScale,
                    failure.and_then(|failure| failure.reason),
                    failure.and_then(|failure| ProblemDetail::message(failure.message)),
                ),
                failing,
            ),
            (None, Some(limited)) => (at_maximum(), limited),
            (None, None) => return None,
        };
        let kind = ProblemKind::Scaling(Scaler::NodePool, issue);
        Some(Problem {
            detail,
            ..self.problem(kind, subject, None, reason, Some(since))
        })
    }

    /// The problems of every NodeClaim of a complete list, and `history` brought up to date.
    pub fn node_claims<'a>(
        &self,
        claims: impl IntoIterator<Item = &'a NodeClaim>,
        history: &mut ScalerHistory,
    ) -> Vec<Problem> {
        let found = claims
            .into_iter()
            .filter_map(|claim| self.node_claim_seen(claim, history))
            .collect();
        history.forget_unseen(self.now);
        found
    }

    /// The problem of one NodeClaim judged from this object alone, as if Flint had never seen
    /// it before. Test-only, so production code has to keep a [`ScalerHistory`].
    #[cfg(test)]
    pub fn node_claim(&self, claim: &NodeClaim) -> Option<Problem> {
        self.node_claim_seen(claim, &mut ScalerHistory::default())
    }

    /// The problem of one NodeClaim, if it has been stuck for longer than
    /// [`NODE_CLAIM_INITIALIZE_GRACE`], or [`SCALER_CANNOT_SCALE_GRACE`] when several nodes
    /// match it. Grouped under the NodePool that owns it.
    pub fn node_claim_seen(
        &self,
        claim: &NodeClaim,
        history: &mut ScalerHistory,
    ) -> Option<Problem> {
        let meta = &claim.metadata;
        if meta.deletion_timestamp.is_some() {
            return None;
        }
        let subject = scaler_subject(Scaler::NodeClaim, meta)?;
        let stuck = claim.stuck();
        let seen = history.seen.entry(subject.clone()).or_default();
        seen.at = Some(self.now);
        let since = seen.failing(stuck.map(|(_, _, since)| since.unwrap_or(self.now)), self)?;
        let grace = match stuck {
            Some((ProblemReason::MultipleNodesFound, ..)) => SCALER_CANNOT_SCALE_GRACE,
            _ => NODE_CLAIM_INITIALIZE_GRACE,
        };
        if self.within(since, grace) {
            return None;
        }
        let kind = ProblemKind::Scaling(Scaler::NodeClaim, ScalingIssue::CannotScale);
        let owner = node_pool_of(meta);
        let reason = stuck.map(|(reason, ..)| reason);
        let detail = stuck.and_then(|(_, message, _)| ProblemDetail::message(message));
        Some(Problem {
            detail,
            ..self.problem(kind, subject, owner, reason, Some(since))
        })
    }
}

/// The NodePool that owns a NodeClaim, by its owner reference, which Karpenter does not mark
/// as the controller.
fn node_pool_of(meta: &ObjectMeta) -> Option<ProblemOwner> {
    Some(ProblemOwner {
        group: GROUP.to_owned(),
        kind: NODE_POOL.to_owned(),
        name: node_pool_name(meta)?.to_owned(),
    })
}

/// The name of the NodePool that owns a NodeClaim, as [`node_pool_of`].
fn node_pool_name(meta: &ObjectMeta) -> Option<&str> {
    meta.owner_references
        .as_deref()?
        .iter()
        .find(|owner| owner.kind == NODE_POOL && api_group(&owner.api_version) == GROUP)
        .map(|owner| owner.name.as_str())
}

#[cfg(test)]
#[path = "karpenter_tests.rs"]
mod tests;
