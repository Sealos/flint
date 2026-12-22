//! The objects of a cluster that something holds where they are: a KEDA ScaledObject paused or
//! held, a HorizontalPodAutoscaler Flint holds, a node protected from Karpenter disruption.
//!
//! A hold is a choice someone made, not a problem: it is counted here, apart from
//! [`crate::problems`], and never ranks a cluster, colours a count or alerts. A kind that could
//! not be read is said so, never counted as holding nothing.

use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;
use k8s_openapi::api::core::v1::Node;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

use crate::autoscaler_hold::{self, HPA_HELD};
use crate::karpenter_protect;
use crate::problems::ScaledObject;
use crate::read::KindId;
use crate::telemetry::{KindCheck, WatchedKind};

/// A kind whose objects can be held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HeldKind {
    ScaledObjects,
    Hpas,
    Nodes,
}

impl HeldKind {
    /// Every kind, in display order.
    pub const ALL: [Self; 3] = [Self::ScaledObjects, Self::Hpas, Self::Nodes];

    pub const fn watched(self) -> WatchedKind {
        match self {
            Self::ScaledObjects => WatchedKind::ScaledObjects,
            Self::Hpas => WatchedKind::HorizontalPodAutoscalers,
            Self::Nodes => WatchedKind::Nodes,
        }
    }
}

/// A held object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldObject {
    pub namespace: Option<String>,
    pub name: String,
    pub uid: Option<String>,
}

impl HeldObject {
    fn of(meta: &ObjectMeta) -> Option<Self> {
        Some(Self {
            namespace: meta.namespace.clone(),
            name: meta.name.clone()?,
            uid: meta.uid.clone(),
        })
    }
}

/// The held objects of one kind, as far as they are known.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum HeldRead {
    /// Not read yet: nothing to say either way.
    #[default]
    Waiting,
    /// It could not be read, so something may be held.
    Unchecked,
    /// Every held one, or none on a cluster that does not serve the kind.
    Known(Vec<HeldObject>),
}

/// The held objects of one cluster.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldObjects {
    /// By [`HeldKind::ALL`].
    reads: [HeldRead; HeldKind::ALL.len()],
}

impl HeldObjects {
    pub fn from_fn(read: impl Fn(HeldKind) -> HeldRead) -> Self {
        Self {
            reads: HeldKind::ALL.map(read),
        }
    }

    pub fn get(&self, kind: HeldKind) -> &HeldRead {
        &self.reads[kind as usize]
    }
}

/// `held`, the held objects of `kind` if its list is current, as `check` says it stands.
pub(crate) fn read_of(
    kind: HeldKind,
    check: &KindCheck,
    held: Option<impl Iterator<Item = HeldObject>>,
) -> HeldRead {
    match (check, held) {
        (KindCheck::Current, Some(held)) => HeldRead::Known(held.collect()),
        (KindCheck::Starting, _) => HeldRead::Waiting,
        (check, _) if check.known(kind.watched()) => HeldRead::Known(Vec::new()),
        _ => HeldRead::Unchecked,
    }
}

/// `scaled` if KEDA has it paused or held.
pub(crate) fn scaled_object(scaled: &ScaledObject) -> Option<HeldObject> {
    scaled
        .is_paused()
        .then(|| HeldObject::of(&scaled.metadata))
        .flatten()
}

/// `hpa` if a hold is saved on it, read exactly as its detail reads it.
pub(crate) fn hpa(hpa: &HorizontalPodAutoscaler) -> Option<HeldObject> {
    // Nearly none carries the annotation: only those are looked at in full.
    let marked = hpa
        .metadata
        .annotations
        .as_ref()
        .is_some_and(|all| all.contains_key(HPA_HELD));
    if !marked {
        return None;
    }
    let kind = KindId::new("autoscaling", "horizontalpodautoscalers");
    let object = serde_json::to_value(hpa).ok()?;
    autoscaler_hold::state(&kind, &object)?
        .is_held()
        .then(|| HeldObject::of(&hpa.metadata))
        .flatten()
}

/// `node` if it is protected from Karpenter disruption.
pub(crate) fn node(node: &Node) -> Option<HeldObject> {
    let meta = &node.metadata;
    let value = |all: &Option<std::collections::BTreeMap<String, String>>, key: &str| {
        all.as_ref().and_then(|all| all.get(key)).cloned()
    };
    karpenter_protect::protects(
        value(&meta.labels, karpenter_protect::NODE_POOL_LABEL).as_deref(),
        value(&meta.annotations, karpenter_protect::DO_NOT_DISRUPT).as_deref(),
        meta.owner_references
            .iter()
            .flatten()
            .map(|owner| (owner.kind.as_str(), owner.api_version.as_str())),
    )
    .then(|| HeldObject::of(meta))
    .flatten()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::cluster::SafeErrorText;
    use crate::telemetry::{CheckFailure, FailureCause};

    fn failed(cause: FailureCause) -> KindCheck {
        KindCheck::Failed(CheckFailure {
            cause,
            detail: SafeErrorText::reduced("refused"),
        })
    }

    #[test]
    fn a_kind_that_could_not_be_read_is_never_counted_as_none() {
        let none = || None::<std::iter::Empty<HeldObject>>;
        let scaled = HeldKind::ScaledObjects;
        let read = |check: &KindCheck| read_of(scaled, check, none());
        assert_eq!(read(&KindCheck::Starting), HeldRead::Waiting);
        assert_eq!(read(&failed(FailureCause::Forbidden)), HeldRead::Unchecked);
        assert_eq!(read(&KindCheck::TooLarge), HeldRead::Unchecked);
        // Without KEDA there is nothing it could pause. HPAs are served everywhere.
        let absent = failed(FailureCause::NotServed);
        assert_eq!(read(&absent), HeldRead::Known(Vec::new()));
        assert_eq!(
            read_of(HeldKind::Hpas, &absent, none()),
            HeldRead::Unchecked
        );
    }

    #[test]
    fn only_a_readable_saved_hold_holds_an_hpa() {
        let autoscaler = |held: Option<&str>, owner: Option<&str>| {
            let mut object = json!({
                "metadata": {"name": "web", "namespace": "demo", "uid": "u"},
                "spec": {"minReplicas": 3, "maxReplicas": 3,
                    "scaleTargetRef": {"kind": "Deployment", "name": "web"}},
            });
            if let Some(held) = held {
                object["metadata"]["annotations"] = json!({HPA_HELD: held});
            }
            if let Some(owner) = owner {
                object["metadata"]["ownerReferences"] = json!([{"kind": owner, "apiVersion": "keda.sh/v1alpha1", "name": "s", "uid": "o"}]);
            }
            hpa(&serde_json::from_value(object).unwrap())
        };
        let saved = r#"{"minReplicas":2,"maxReplicas":10,"heldReplicas":3}"#;
        let held = autoscaler(Some(saved), None).expect("held");
        assert_eq!(
            (held.namespace.as_deref(), held.name.as_str()),
            (Some("demo"), "web")
        );
        assert_eq!(autoscaler(None, None), None);
        assert_eq!(autoscaler(Some("3"), None), None);
        assert_eq!(autoscaler(Some(saved), Some("ScaledObject")), None);
    }

    #[test]
    fn a_node_counts_only_when_karpenter_would_leave_it() {
        let of = |labels, annotations| {
            let object =
                json!({"metadata": {"name": "n", "labels": labels, "annotations": annotations}});
            node(&serde_json::from_value(object).unwrap())
        };
        let pool = json!({"karpenter.sh/nodepool": "default"});
        let protects = json!({"karpenter.sh/do-not-disrupt": "true"});
        assert!(of(pool.clone(), protects.clone()).is_some());
        assert_eq!(of(json!({}), protects), None);
        assert_eq!(
            of(pool, json!({"karpenter.sh/do-not-disrupt": "yes"})),
            None
        );
    }
}
