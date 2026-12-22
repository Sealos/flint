//! KEDA ScaledObjects as autoscaler problems (#934).
//!
//! A ScaledObject cannot scale when its `Ready` condition is False, or when its `Fallback`
//! condition is True: its triggers fail and it holds its fallback replicas. KEDA's conditions
//! carry no transition time, so the grace counts from the first pass that saw the failure, in
//! the feed's [`ScalerHistory`], and survives a condition that flaps within it.
//!
//! KEDA drives each ScaledObject through an HPA it owns. That HPA's problems, cannot scale or at
//! its maximum by the rules of [`Classifier::hpa_seen`], belong to the ScaledObject: matched by
//! controller owner reference, never by name, they become one problem of the ScaledObject, which
//! keeps its own failure first. A paused ScaledObject has no problem, its HPA's included: paused
//! by KEDA's condition or by its pause annotations. An HPA whose ScaledObject is not in the
//! current list, deleted or unreadable, keeps its problem.

// module-tests: keda_tests.rs

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use k8s_openapi::NamespaceResourceScope;
use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use serde::{Deserialize, Serialize};

use crate::autoscaler_hold::{HoldState, keda_state_of};
use crate::conditions::{ConditionHealth, condition_health};

use super::{
    Classifier, Problem, ProblemDetail, ProblemKind, ProblemReason, ProblemSubject,
    SCALER_CANNOT_SCALE_GRACE, Scaler, ScalerHistory, ScalingIssue, api_group, scaler_subject,
};

/// KEDA's API group.
pub(super) const GROUP: &str = "keda.sh";
/// The version of KEDA's API that serves ScaledObjects.
const VERSION: &str = "v1alpha1";
/// The kind of a ScaledObject.
pub(super) const KIND: &str = "ScaledObject";
/// The plural resource name of ScaledObjects.
pub(super) const RESOURCE: &str = "scaledobjects";

/// The condition saying whether KEDA can scale the ScaledObject's target.
const READY: &str = "Ready";
/// The condition saying whether a failing trigger made it hold its fallback replicas.
const FALLBACK: &str = "Fallback";
/// The condition saying whether it is paused.
const PAUSED: &str = "Paused";

/// A KEDA ScaledObject, with only what problems read: its metadata and its conditions.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct ScaledObject {
    pub metadata: ObjectMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ScaledObjectStatus>,
}

/// What KEDA reports of a ScaledObject.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct ScaledObjectStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<ScaledObjectCondition>>,
}

/// One of KEDA's conditions, which have no transition time.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct ScaledObjectCondition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl kube::Resource for ScaledObject {
    type DynamicType = ();
    type Scope = NamespaceResourceScope;

    fn kind(_: &()) -> Cow<'_, str> {
        KIND.into()
    }

    fn group(_: &()) -> Cow<'_, str> {
        GROUP.into()
    }

    fn version(_: &()) -> Cow<'_, str> {
        VERSION.into()
    }

    fn plural(_: &()) -> Cow<'_, str> {
        RESOURCE.into()
    }

    fn meta(&self) -> &ObjectMeta {
        &self.metadata
    }

    fn meta_mut(&mut self) -> &mut ObjectMeta {
        &mut self.metadata
    }
}

impl ScaledObject {
    fn condition(&self, type_: &str) -> Option<&ScaledObjectCondition> {
        self.status
            .as_ref()?
            .conditions
            .as_deref()?
            .iter()
            .find(|c| c.type_ == type_)
    }

    /// Whether it is paused: KEDA says so, or its pause annotations do, read as
    /// [`autoscaler_hold`](crate::autoscaler_hold) reads them. A `paused` of false, whose effect
    /// depends on the KEDA version, or a held count KEDA cannot read, does not count.
    pub fn is_paused(&self) -> bool {
        let annotations = self.metadata.annotations.as_ref();
        let held = keda_state_of(|name| annotations?.get(name).map(|value| Some(value.as_str())));
        matches!(held, HoldState::Paused | HoldState::Held(_))
            || self.condition(PAUSED).is_some_and(|c| c.status == "True")
    }

    /// Why it cannot scale now, if it cannot, and that condition's message: `Ready` False first,
    /// then `Fallback` True. A paused one never fails.
    fn failure(&self) -> Option<(Option<ProblemReason>, Option<&str>)> {
        if self.is_paused() {
            return None;
        }
        let failed = |type_: &str| {
            self.condition(type_)
                .filter(|c| {
                    condition_health(type_, &c.status, c.reason.as_deref())
                        == ConditionHealth::Failing
                })
                .map(|c| {
                    (
                        ProblemReason::of_keda(c.reason.as_deref()),
                        c.message.as_deref(),
                    )
                })
        };
        failed(READY).or_else(|| {
            failed(FALLBACK)
                .map(|(reason, message)| (reason.or(Some(ProblemReason::FallbackExists)), message))
        })
    }
}

impl Classifier {
    /// The autoscaler problems of a pass with ScaledObjects: `hpa_problems`, from
    /// [`Classifier::hpas`] over `hpas`, with those of HPAs a listed ScaledObject owns moved
    /// under it, and the ScaledObjects' own. `history` is brought up to date.
    ///
    /// An HPA's problem moves only to a ScaledObject in `scaled_objects`: one deleted since,
    /// or any while `scaled_objects` is `None` because they cannot be read, leaves it under the
    /// HPA, whose pause is then not known.
    pub fn keda<'a>(
        &self,
        scaled_objects: Option<impl IntoIterator<Item = &'a ScaledObject>>,
        hpas: impl IntoIterator<Item = &'a HorizontalPodAutoscaler>,
        hpa_problems: Vec<Problem>,
        history: &mut ScalerHistory,
    ) -> Vec<Problem> {
        let mut own: Vec<Problem> = Vec::new();
        // Whether each listed ScaledObject is paused, by uid.
        let mut listed: HashMap<&str, bool> = HashMap::new();
        let readable = scaled_objects.is_some();
        for scaled in scaled_objects.into_iter().flatten() {
            if let Some(uid) = scaled.metadata.uid.as_deref() {
                listed.insert(uid, scaled.is_paused());
            }
            own.extend(self.scaled_object_seen(scaled, history));
        }
        if readable {
            history.forget_unseen(self.now);
        }

        let owners: HashMap<(&str, &str), &OwnerReference> = hpas
            .into_iter()
            .filter_map(|hpa| {
                let meta = &hpa.metadata;
                let key = (meta.namespace.as_deref()?, meta.name.as_deref()?);
                Some((key, scaled_object_owner(meta)?))
            })
            .collect();
        let mut found = Vec::with_capacity(hpa_problems.len() + own.len());
        // Its own failure first, then its HPA's: one problem per ScaledObject.
        let mut taken: HashSet<ProblemSubject> = own
            .iter()
            .map(|problem| problem.id.subject.clone())
            .collect();
        found.append(&mut own);
        let mut moved = Vec::new();
        for problem in hpa_problems {
            let owner = match &problem.id.subject {
                ProblemSubject::Scaler {
                    scaler: Scaler::Hpa,
                    namespace,
                    name,
                    ..
                } => owners
                    .get(&(namespace.as_str(), name.as_str()))
                    .and_then(|owner| {
                        Some((namespace.clone(), *owner, *listed.get(owner.uid.as_str())?))
                    }),
                _ => None,
            };
            let Some((namespace, owner, paused)) = owner else {
                found.push(problem);
                continue;
            };
            if paused {
                continue;
            }
            let ProblemKind::Scaling(_, issue) = problem.id.kind else {
                continue;
            };
            let subject = ProblemSubject::Scaler {
                scaler: Scaler::Keda,
                namespace,
                name: owner.name.clone(),
                uid: Some(owner.uid.clone()),
            };
            moved.push((issue, subject, problem));
        }
        // Cannot scale before at its maximum.
        moved.sort_by_key(|(issue, ..)| *issue);
        for (issue, subject, problem) in moved {
            if !taken.insert(subject.clone()) {
                continue;
            }
            let kind = ProblemKind::Scaling(Scaler::Keda, issue);
            found.push(self.problem(kind, subject, None, problem.reason, problem.since));
        }
        found
    }

    /// The problem of one ScaledObject judged from this object alone, as if Flint had never
    /// seen it before. Test-only, so production code has to keep a [`ScalerHistory`].
    #[cfg(test)]
    pub fn scaled_object(&self, scaled: &ScaledObject) -> Option<Problem> {
        self.scaled_object_seen(scaled, &mut ScalerHistory::default())
    }

    /// The problem of one ScaledObject, if it has failed for longer than
    /// [`SCALER_CANNOT_SCALE_GRACE`] since `history` first saw the failure. A failure counts as
    /// over only once it has stayed away for a whole grace.
    pub fn scaled_object_seen(
        &self,
        scaled: &ScaledObject,
        history: &mut ScalerHistory,
    ) -> Option<Problem> {
        let meta = &scaled.metadata;
        if meta.deletion_timestamp.is_some() {
            return None;
        }
        let subject = scaler_subject(Scaler::Keda, meta)?;
        let failure = scaled.failure();
        let seen = history.seen.entry(subject.clone()).or_default();
        seen.at = Some(self.now);
        let since = seen.failing(failure.map(|_| self.now), self)?;
        if self.within(since, SCALER_CANNOT_SCALE_GRACE) {
            return None;
        }
        let kind = ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale);
        let reason = failure.and_then(|(reason, _)| reason);
        let detail = failure.and_then(|(_, message)| ProblemDetail::message(message));
        Some(Problem {
            detail,
            ..self.problem(kind, subject, None, reason, Some(since))
        })
    }
}

/// The ScaledObject that controls an object, by its owner reference.
fn scaled_object_owner(meta: &ObjectMeta) -> Option<&OwnerReference> {
    meta.owner_references.as_deref()?.iter().find(|owner| {
        owner.controller == Some(true)
            && owner.kind == KIND
            && api_group(&owner.api_version) == GROUP
    })
}

#[cfg(test)]
#[path = "keda_tests.rs"]
mod tests;
