//! Protect a node from Karpenter disruption, and remove that protection (#940): Karpenter v1
//! does not voluntarily disrupt (consolidate, or replace for drift) a node annotated
//! `karpenter.sh/do-not-disrupt: "true"`. Forceful disruption (expiry, interruption, deletion)
//! still removes it. The write path (`write_actions`) runs both changes
//! through the write gate like any other resource action, as a merge patch of that annotation
//! alone.
//!
//! Only a node Karpenter manages has them. Karpenter v1 labels each node it launched with its
//! NodePool and makes the node's NodeClaim its owner: either says Karpenter manages it.
//! Karpenter reads the annotation as protecting only when it is exactly `"true"`, so another
//! value is not protection: Protect replaces it and Unprotect removes it.

use serde_json::{Value, json};

/// Karpenter's annotation that keeps it from disrupting a node.
pub const DO_NOT_DISRUPT: &str = "karpenter.sh/do-not-disrupt";

/// The label Karpenter v1 puts on every node it launched: the NodePool it came from.
pub const NODE_POOL_LABEL: &str = "karpenter.sh/nodepool";

/// The key under which a list row of a protected node carries its protection, beside its
/// labels, as [`crate::Row::protected_from_disruption`] reads it. Not a label: a node's own
/// label of this name is dropped from its row.
pub const ROW_PROTECTED_KEY: &str = "flint:karpenter-protected";

/// Karpenter's API group, which a cluster running it serves.
pub const GROUP: &str = "karpenter.sh";

/// The kind Karpenter v1 serves for each node it launches, and owns each node by.
pub const NODE_CLAIMS: &str = "nodeclaims";

/// The taint Karpenter v1's disruption and termination controllers put on a node they have
/// chosen to disrupt, before replacing it (`karpenter.sh/disrupted:NoSchedule`).
pub const DISRUPTED_TAINT: &str = "karpenter.sh/disrupted";

/// A change to a node's protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtectChange {
    /// Set `do-not-disrupt: "true"`.
    Protect,
    /// Remove `do-not-disrupt`.
    Unprotect,
}

impl ProtectChange {
    fn verb(self) -> &'static str {
        match self {
            ProtectChange::Protect => "protect",
            ProtectChange::Unprotect => "unprotect",
        }
    }
}

/// A node's protection from Karpenter disruption, as its object says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protection {
    /// Karpenter does not manage it: neither change applies.
    NotManaged,
    /// No `do-not-disrupt` annotation.
    Unprotected,
    /// `do-not-disrupt: "true"`.
    Protected,
    /// A `do-not-disrupt` that is not `"true"`, which Karpenter does not read as protection.
    Other,
}

impl Protection {
    /// Whether Karpenter leaves the node alone: `None` when it does not manage it.
    pub fn is_protected(self) -> Option<bool> {
        match self {
            Protection::NotManaged => None,
            Protection::Protected => Some(true),
            Protection::Unprotected | Protection::Other => Some(false),
        }
    }
}

/// The protection of the node `object`.
pub fn state(object: &Value) -> Protection {
    if !is_managed(object) {
        return Protection::NotManaged;
    }
    match raw(object) {
        None => Protection::Unprotected,
        Some(Value::String(value)) if value == "true" => Protection::Protected,
        Some(_) => Protection::Other,
    }
}

/// Whether Karpenter leaves a node alone, from the parts of its metadata that say so: its
/// NodePool label `pool`, its `do-not-disrupt` `annotation` and its owners' kinds and API
/// versions. The same answer as [`state`] being [`Protection::Protected`].
pub(crate) fn protects<'a>(
    pool: Option<&str>,
    annotation: Option<&str>,
    owners: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> bool {
    let labelled = pool.is_some_and(|pool| !pool.is_empty());
    let owned = || {
        owners
            .into_iter()
            .any(|(kind, version)| kind == "NodeClaim" && version.starts_with("karpenter.sh/"))
    };
    annotation == Some("true") && (labelled || owned())
}

/// Whether Karpenter v1 manages the node `object`: it has Karpenter's NodePool label, or a
/// Karpenter NodeClaim owns it.
pub fn is_managed(object: &Value) -> bool {
    let labelled = object
        .pointer("/metadata/labels")
        .and_then(|labels| labels.get(NODE_POOL_LABEL))
        .and_then(Value::as_str)
        .is_some_and(|pool| !pool.is_empty());
    let owned = object
        .pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .is_some_and(|owners| {
            owners.iter().any(|owner| {
                owner.get("kind").and_then(Value::as_str) == Some("NodeClaim")
                    && owner
                        .get("apiVersion")
                        .and_then(Value::as_str)
                        .is_some_and(|version| version.starts_with("karpenter.sh/"))
            })
        });
    labelled || owned
}

/// Whether Karpenter has already chosen the node `object` for disruption: it carries Karpenter's
/// `disrupted` NoSchedule taint. The annotation may not stop a replacement queued by then.
pub fn is_disrupting(object: &Value) -> bool {
    object
        .pointer("/spec/taints")
        .and_then(Value::as_array)
        .is_some_and(|taints| {
            taints.iter().any(|taint| {
                taint.get("key").and_then(Value::as_str) == Some(DISRUPTED_TAINT)
                    && taint.get("effect").and_then(Value::as_str) == Some("NoSchedule")
            })
        })
}

fn raw(object: &Value) -> Option<&Value> {
    object.pointer("/metadata/annotations")?.get(DO_NOT_DISRUPT)
}

/// Why `change` is not offered on a node in `state`, after the node's name: Karpenter does not
/// manage it, or the change would do nothing.
pub fn refused(change: ProtectChange, state: Protection) -> Option<&'static str> {
    match (change, state) {
        (_, Protection::NotManaged) => Some("is not managed by Karpenter"),
        (ProtectChange::Protect, Protection::Protected) => {
            Some("is protected from Karpenter disruption already")
        }
        (ProtectChange::Unprotect, Protection::Unprotected) => {
            Some("is not protected from Karpenter disruption")
        }
        _ => None,
    }
}

/// Why a review refuses `change` to a node in `state`, as the whole message: none when it is
/// allowed.
pub(crate) fn invalid(change: ProtectChange, state: Protection) -> Option<String> {
    let why = refused(change, state)?;
    Some(match state {
        Protection::NotManaged => format!("Can't {} it: it {why}.", change.verb()),
        _ => format!("Nothing to change: it {why}."),
    })
}

/// What a review of a change to `live` binds it to, exactly as read: the raw annotation (two
/// values that read alike are still told apart) and whether Karpenter manages the node.
pub(crate) fn binding(live: &Value) -> Value {
    json!({
        "annotations": {DO_NOT_DISRUPT: raw(live).cloned().unwrap_or(Value::Null)},
        "managed": is_managed(live),
    })
}

/// The JSON Merge Patch of `change`, bound to the node's `uid`: the annotation alone.
pub(crate) fn patch(uid: &str, change: ProtectChange) -> Value {
    let value = match change {
        ProtectChange::Protect => Value::from("true"),
        ProtectChange::Unprotect => Value::Null,
    };
    json!({"metadata": {"uid": uid, "annotations": {DO_NOT_DISRUPT: value}}})
}

/// Whether the cluster kept `change`: `written` has the annotation as sent, or none for a
/// removal.
pub(crate) fn kept(change: ProtectChange, written: &Value) -> bool {
    match change {
        ProtectChange::Protect => raw(written) == Some(&Value::from("true")),
        ProtectChange::Unprotect => raw(written).is_none_or(Value::is_null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(labels: Value, owners: Value, annotations: Value) -> Value {
        json!({"metadata": {"name": "ip-10-0-1-2", "labels": labels,
                            "ownerReferences": owners, "annotations": annotations}})
    }

    fn claim_owner() -> Value {
        json!([{"apiVersion": "karpenter.sh/v1", "kind": "NodeClaim", "name": "general-abc",
                "uid": "u"}])
    }

    fn pooled(annotations: Value) -> Value {
        node(json!({NODE_POOL_LABEL: "general"}), json!([]), annotations)
    }

    // covers UP-140: Karpenter manages a node it labelled with a NodePool, or one its NodeClaim
    // owns; any other node has neither change.
    #[test]
    fn a_node_is_karpenters_by_its_node_pool_label_or_node_claim_owner() {
        assert!(is_managed(&pooled(json!({}))));
        assert!(is_managed(&node(json!({}), claim_owner(), json!({}))));
        for other in [
            node(json!({}), json!([]), json!({})),
            node(json!({NODE_POOL_LABEL: ""}), json!([]), json!({})),
            node(
                json!({"karpenter.sh/registered": "true"}),
                json!([]),
                json!({}),
            ),
            node(
                json!({}),
                json!([{"apiVersion": "example.com/v1", "kind": "NodeClaim", "name": "x"}]),
                json!({}),
            ),
            json!({"metadata": {"name": "bare"}}),
        ] {
            assert!(!is_managed(&other), "{other}");
            assert_eq!(state(&other), Protection::NotManaged);
            for change in [ProtectChange::Protect, ProtectChange::Unprotect] {
                assert_eq!(
                    refused(change, Protection::NotManaged),
                    Some("is not managed by Karpenter")
                );
                let why = invalid(change, Protection::NotManaged).unwrap();
                assert!(why.starts_with("Can't "), "{why}");
            }
        }
    }

    // covers UP-140: only "true" protects, as Karpenter reads it; another value is not
    // protection, and either change applies over it.
    #[test]
    fn the_annotation_is_read_as_karpenter_reads_it() {
        assert_eq!(state(&pooled(json!({}))), Protection::Unprotected);
        assert_eq!(
            state(&pooled(json!({DO_NOT_DISRUPT: "true"}))),
            Protection::Protected
        );
        for other in [json!("True"), json!("false"), json!(""), json!(true)] {
            let read = state(&pooled(json!({DO_NOT_DISRUPT: other.clone()})));
            assert_eq!(read, Protection::Other, "{other}");
            assert_eq!(read.is_protected(), Some(false));
            assert_eq!(refused(ProtectChange::Protect, read), None);
            assert_eq!(refused(ProtectChange::Unprotect, read), None);
        }
        assert!(refused(ProtectChange::Protect, Protection::Protected).is_some());
        assert!(refused(ProtectChange::Unprotect, Protection::Unprotected).is_some());
        assert_eq!(
            refused(ProtectChange::Protect, Protection::Unprotected),
            None
        );
        assert_eq!(
            refused(ProtectChange::Unprotect, Protection::Protected),
            None
        );
        let why = invalid(ProtectChange::Protect, Protection::Protected).unwrap();
        assert!(why.starts_with("Nothing to change"), "{why}");
    }

    // covers UP-140: each change is a merge patch of the annotation alone, bound to the uid.
    #[test]
    fn each_change_patches_the_annotation_alone() {
        assert_eq!(
            patch("uid-1", ProtectChange::Protect),
            json!({"metadata": {"uid": "uid-1", "annotations": {DO_NOT_DISRUPT: "true"}}})
        );
        assert_eq!(
            patch("uid-1", ProtectChange::Unprotect),
            json!({"metadata": {"uid": "uid-1", "annotations": {DO_NOT_DISRUPT: null}}})
        );
    }

    // covers UP-140: a review binds the raw annotation, so two values that read alike are
    // told apart, and whether Karpenter manages the node.
    #[test]
    fn a_review_binds_the_raw_annotation() {
        let falsy = pooled(json!({DO_NOT_DISRUPT: "false"}));
        let empty = pooled(json!({DO_NOT_DISRUPT: ""}));
        assert_eq!(state(&falsy), state(&empty));
        assert_ne!(binding(&falsy), binding(&empty));
        assert_eq!(
            binding(&pooled(json!({"other": "x"}))),
            json!({"annotations": {DO_NOT_DISRUPT: null}, "managed": true})
        );
        assert_ne!(
            binding(&pooled(json!({}))),
            binding(&node(json!({}), json!([]), json!({})))
        );
    }

    // covers UP-140: a node Karpenter has chosen to disrupt carries its `disrupted` NoSchedule
    // taint; another taint, or the key with another effect, is not that.
    #[test]
    fn a_node_being_disrupted_carries_karpenters_taint() {
        let tainted = |taints: Value| {
            let mut node = pooled(json!({}));
            node["spec"] = json!({"taints": taints});
            node
        };
        assert!(is_disrupting(&tainted(
            json!([{"key": DISRUPTED_TAINT, "effect": "NoSchedule"}])
        )));
        assert!(is_disrupting(&tainted(json!([
            {"key": "node.kubernetes.io/unschedulable", "effect": "NoSchedule"},
            {"key": DISRUPTED_TAINT, "effect": "NoSchedule"},
        ]))));
        for other in [
            json!([]),
            json!([{"key": DISRUPTED_TAINT, "effect": "NoExecute"}]),
            json!([{"key": "karpenter.sh/unregistered", "effect": "NoExecute"}]),
        ] {
            assert!(!is_disrupting(&tainted(other.clone())), "{other}");
        }
        assert!(!is_disrupting(&pooled(json!({}))));
    }

    // covers UP-140: a change is kept only with the annotation as sent.
    #[test]
    fn a_change_is_kept_only_as_sent() {
        let protect = ProtectChange::Protect;
        let unprotect = ProtectChange::Unprotect;
        assert!(kept(protect, &pooled(json!({DO_NOT_DISRUPT: "true"}))));
        assert!(!kept(protect, &pooled(json!({}))));
        assert!(!kept(protect, &pooled(json!({DO_NOT_DISRUPT: "yes"}))));
        assert!(kept(unprotect, &pooled(json!({"other": "x"}))));
        assert!(kept(unprotect, &json!({"metadata": {}})));
        assert!(!kept(unprotect, &pooled(json!({DO_NOT_DISRUPT: "true"}))));
    }
}
