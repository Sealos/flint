//! Pause, hold and resume an autoscaler (#936): which kinds have them, what their state is, and
//! what each change writes. One `Definition` per kind; a kind added here gets the actions it
//! lists, and the write path (`write_actions`) runs them through the write gate like any other
//! resource action.
//!
//! A KEDA ScaledObject is paused and held by KEDA's own annotations: `paused` stops scaling at
//! the current count, `paused-replicas` scales its workload to a count and stops there, and wins
//! when both are set. Resume removes both, and only them: anything else changed during a hold
//! (the held count included) is kept.
//!
//! KEDA versions read `paused` differently: up to 2.12 its mere presence pauses, later ones read
//! it with Go's `ParseBool` and pause on a value that is not a boolean. So any value but a false
//! pauses on every version, and a false is [`HoldState::Unreadable`]: what it does depends on the
//! version. Pause is refused on such a scaler; Resume removes the annotation.

use serde_json::{Value, json};

use crate::read::KindId;

/// KEDA's annotation that stops a ScaledObject scaling at its current count.
pub const KEDA_PAUSED: &str = "autoscaling.keda.sh/paused";

/// KEDA's annotation that scales a ScaledObject's workload to a count and stops there.
pub const KEDA_PAUSED_REPLICAS: &str = "autoscaling.keda.sh/paused-replicas";

/// What a menu offers for an autoscaler, before any count is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoldAction {
    Pause,
    Hold,
    Resume,
}

/// A change to an autoscaler's pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldChange {
    /// Stop scaling at the current count.
    Pause,
    /// Scale to `replicas` and stop scaling there.
    Hold { replicas: u32 },
    /// Scale again, keeping whatever changed during the hold.
    Resume,
}

impl HoldChange {
    pub fn action(self) -> HoldAction {
        match self {
            HoldChange::Pause => HoldAction::Pause,
            HoldChange::Hold { .. } => HoldAction::Hold,
            HoldChange::Resume => HoldAction::Resume,
        }
    }

    /// Whether the live state must still be the one reviewed when the change runs. A pause or
    /// a hold replaces what it reviewed; a resume removes the pause whatever it became since.
    pub fn binds_to_state(self) -> bool {
        !matches!(self, HoldChange::Resume)
    }
}

/// Whether, and how, an autoscaler is paused, as its object says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldState {
    /// It scales.
    Scaling,
    /// It stays at the count it had when paused.
    Paused,
    /// It holds its workload at this count.
    Held(u32),
    /// A pause annotation whose effect is not known: a count KEDA cannot read, or a `paused`
    /// that only some KEDA versions follow.
    Unreadable,
}

/// One kind's pause, hold and resume.
struct Definition {
    /// `plural.group`, as a [`KindId`] says it.
    kind: &'static str,
    /// What it offers, in menu order.
    actions: &'static [HoldAction],
    /// Its state, as an object of this kind says it.
    state: fn(&Value) -> HoldState,
    /// The JSON Merge Patch of `change` to the live object, without the uid it is bound to.
    patch: fn(HoldChange, &Value) -> Value,
    /// The state `change` leaves.
    after: fn(HoldChange) -> HoldState,
}

const KEDA_SCALED_OBJECT: Definition = Definition {
    kind: "scaledobjects.keda.sh",
    actions: &[HoldAction::Pause, HoldAction::Hold, HoldAction::Resume],
    state: keda_state,
    patch: keda_patch,
    after: keda_after,
};

const DEFINITIONS: [Definition; 1] = [KEDA_SCALED_OBJECT];

fn definition(kind: &KindId) -> Option<&'static Definition> {
    DEFINITIONS.iter().find(|d| d.kind == kind.as_str())
}

/// What objects of `kind` offer, in menu order: nothing for a kind without them.
pub fn offered(kind: &KindId) -> &'static [HoldAction] {
    definition(kind).map_or(&[], |d| d.actions)
}

/// The state of `object`, of `kind`, if the kind has these actions.
pub fn state(kind: &KindId, object: &Value) -> Option<HoldState> {
    definition(kind).map(|d| (d.state)(object))
}

/// Why a pause over a pause annotation whose effect is not known is refused: it would hide
/// that annotation's effect rather than replace it knowingly.
pub const UNREADABLE_PAUSE: &str = "has a pause annotation that does not say for certain whether KEDA pauses it: Resume removes it";

/// Why `action` is not offered on an object in `state`, before any count is asked for, after
/// the object's name: it would change nothing, or it is a pause over [`HoldState::Unreadable`].
pub fn refused(action: HoldAction, state: HoldState) -> Option<&'static str> {
    match (action, state) {
        (HoldAction::Pause, HoldState::Paused) => Some("is paused already"),
        (HoldAction::Pause, HoldState::Unreadable) => Some(UNREADABLE_PAUSE),
        (HoldAction::Resume, HoldState::Scaling) => Some("is not paused or held"),
        _ => None,
    }
}

/// Why `change` does nothing to an object in `state`, if it does nothing.
pub(crate) fn no_change(change: HoldChange, state: HoldState) -> Option<String> {
    match (change, state) {
        (HoldChange::Pause, HoldState::Paused) => Some("it is paused already".to_owned()),
        (HoldChange::Hold { replicas }, HoldState::Held(held)) if replicas == held => {
            Some(format!("it is held at {held} replicas already"))
        }
        (HoldChange::Resume, HoldState::Scaling) => Some("it is not paused or held".to_owned()),
        _ => None,
    }
}

/// The JSON Merge Patch of `change` to `live`, of `kind`, bound to the object's `uid`.
pub(crate) fn patch(kind: &KindId, uid: &str, change: HoldChange, live: &Value) -> Option<Value> {
    let definition = definition(kind)?;
    let mut patch = (definition.patch)(change, live);
    patch["metadata"]["uid"] = uid.into();
    Some(patch)
}

/// Whether `written`, of `kind`, is in the state `change` leaves: the cluster kept the change.
pub(crate) fn kept(kind: &KindId, change: HoldChange, written: &Value) -> bool {
    definition(kind).is_some_and(|d| (d.state)(written) == (d.after)(change))
}

fn annotation<'a>(object: &'a Value, name: &str) -> Option<&'a Value> {
    object.pointer("/metadata/annotations")?.get(name)
}

fn keda_state(object: &Value) -> HoldState {
    keda_state_of(|name| annotation(object, name).map(Value::as_str))
}

/// A KEDA ScaledObject's pause, from `annotation`, which gives the value of the annotation
/// named, `Some(None)` for one that is not a string.
///
/// As every KEDA version reads them: `paused-replicas` wins, as an `int32` count; `paused`
/// pauses unless it is a false, whose effect depends on the version (see the module).
pub fn keda_state_of<'a>(annotation: impl Fn(&str) -> Option<Option<&'a str>>) -> HoldState {
    if let Some(count) = annotation(KEDA_PAUSED_REPLICAS) {
        return count
            .and_then(|text| text.parse::<i32>().ok())
            .and_then(|n| u32::try_from(n).ok())
            .map_or(HoldState::Unreadable, HoldState::Held);
    }
    match annotation(KEDA_PAUSED) {
        None => HoldState::Scaling,
        Some(Some("0" | "f" | "F" | "false" | "FALSE" | "False")) | Some(None) => {
            HoldState::Unreadable
        }
        Some(Some(_)) => HoldState::Paused,
    }
}

/// Each change sets the whole pause: the other annotation goes, so the one set is the one KEDA
/// follows.
fn keda_patch(change: HoldChange, _live: &Value) -> Value {
    let (paused, replicas) = match change {
        HoldChange::Pause => (Value::from("true"), Value::Null),
        HoldChange::Hold { replicas } => (Value::Null, replicas.to_string().into()),
        HoldChange::Resume => (Value::Null, Value::Null),
    };
    json!({
        "metadata": {
            "annotations": {
                KEDA_PAUSED: paused,
                KEDA_PAUSED_REPLICAS: replicas,
            }
        }
    })
}

fn keda_after(change: HoldChange) -> HoldState {
    match change {
        HoldChange::Pause => HoldState::Paused,
        HoldChange::Hold { replicas } => HoldState::Held(replicas),
        HoldChange::Resume => HoldState::Scaling,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scaled_objects() -> KindId {
        KindId::new("keda.sh", "scaledobjects")
    }

    fn with(annotations: Value) -> Value {
        json!({"metadata": {"name": "web", "annotations": annotations}})
    }

    #[test]
    fn only_scaled_objects_offer_them() {
        assert_eq!(
            offered(&scaled_objects()),
            [HoldAction::Pause, HoldAction::Hold, HoldAction::Resume]
        );
        for kind in [
            KindId::new("keda.sh", "scaledjobs"),
            KindId::new("autoscaling", "horizontalpodautoscalers"),
            KindId::new("apps", "deployments"),
        ] {
            assert!(offered(&kind).is_empty(), "{kind}");
            assert_eq!(state(&kind, &with(json!({}))), None);
        }
    }

    // KEDA's rules: paused-replicas wins over paused, and a count that is not an int32 of 0 or
    // more is not followed. Any paused but a false pauses on every KEDA version; a false pauses
    // up to 2.12 only, so its effect is not known.
    #[test]
    fn the_state_is_read_as_keda_reads_it() {
        let kind = scaled_objects();
        let read = |annotations| state(&kind, &with(annotations)).unwrap();
        assert_eq!(
            state(&kind, &json!({"metadata": {}})),
            Some(HoldState::Scaling)
        );
        assert_eq!(read(json!({"other": "x"})), HoldState::Scaling);
        assert_eq!(read(json!({KEDA_PAUSED: "true"})), HoldState::Paused);
        assert_eq!(read(json!({KEDA_PAUSED: "True"})), HoldState::Paused);
        for value in ["yes", "", "on"] {
            assert_eq!(
                read(json!({KEDA_PAUSED: value})),
                HoldState::Paused,
                "{value:?}"
            );
        }
        for value in ["false", "False", "0", "f"] {
            assert_eq!(
                read(json!({KEDA_PAUSED: value})),
                HoldState::Unreadable,
                "{value:?}"
            );
        }
        assert_eq!(read(json!({KEDA_PAUSED_REPLICAS: "3"})), HoldState::Held(3));
        assert_eq!(read(json!({KEDA_PAUSED_REPLICAS: "0"})), HoldState::Held(0));
        assert_eq!(
            read(json!({KEDA_PAUSED: "true", KEDA_PAUSED_REPLICAS: "2"})),
            HoldState::Held(2)
        );
        for bad in ["-1", "two", "", "2147483648"] {
            assert_eq!(
                read(json!({KEDA_PAUSED_REPLICAS: bad})),
                HoldState::Unreadable,
                "{bad:?}"
            );
        }
    }

    // The annotations exactly as KEDA expects them: string values, and the other one removed.
    #[test]
    fn each_change_writes_keda_annotations() {
        let kind = scaled_objects();
        let live = with(json!({KEDA_PAUSED_REPLICAS: "3", "keep": "me"}));
        assert_eq!(
            patch(&kind, "uid-1", HoldChange::Pause, &live),
            Some(json!({"metadata": {"uid": "uid-1", "annotations": {
                KEDA_PAUSED: "true", KEDA_PAUSED_REPLICAS: null,
            }}}))
        );
        assert_eq!(
            patch(&kind, "uid-1", HoldChange::Hold { replicas: 5 }, &live),
            Some(json!({"metadata": {"uid": "uid-1", "annotations": {
                KEDA_PAUSED: null, KEDA_PAUSED_REPLICAS: "5",
            }}}))
        );
        assert_eq!(
            patch(&kind, "uid-1", HoldChange::Resume, &live),
            Some(json!({"metadata": {"uid": "uid-1", "annotations": {
                KEDA_PAUSED: null, KEDA_PAUSED_REPLICAS: null,
            }}}))
        );
        let deployments = KindId::new("apps", "deployments");
        assert_eq!(patch(&deployments, "uid-1", HoldChange::Pause, &live), None);
    }

    #[test]
    fn a_change_is_kept_when_the_written_object_is_in_its_state() {
        let kind = scaled_objects();
        let held = with(json!({KEDA_PAUSED_REPLICAS: "4"}));
        assert!(kept(&kind, HoldChange::Hold { replicas: 4 }, &held));
        assert!(!kept(&kind, HoldChange::Hold { replicas: 5 }, &held));
        assert!(!kept(&kind, HoldChange::Resume, &held));
        assert!(kept(&kind, HoldChange::Resume, &with(json!({}))));
        assert!(kept(
            &kind,
            HoldChange::Pause,
            &with(json!({KEDA_PAUSED: "true"}))
        ));
    }

    #[test]
    fn a_change_that_does_nothing_says_so() {
        assert!(no_change(HoldChange::Pause, HoldState::Paused).is_some());
        assert!(no_change(HoldChange::Pause, HoldState::Held(2)).is_none());
        assert!(no_change(HoldChange::Hold { replicas: 2 }, HoldState::Held(2)).is_some());
        assert!(no_change(HoldChange::Hold { replicas: 3 }, HoldState::Held(2)).is_none());
        assert!(no_change(HoldChange::Hold { replicas: 2 }, HoldState::Paused).is_none());
        assert!(no_change(HoldChange::Resume, HoldState::Scaling).is_some());
        assert!(no_change(HoldChange::Resume, HoldState::Unreadable).is_none());
        assert_eq!(
            refused(HoldAction::Pause, HoldState::Unreadable),
            Some(UNREADABLE_PAUSE)
        );
        assert!(refused(HoldAction::Pause, HoldState::Paused).is_some());
        assert!(refused(HoldAction::Pause, HoldState::Held(2)).is_none());
        assert!(refused(HoldAction::Hold, HoldState::Unreadable).is_none());
        assert!(refused(HoldAction::Resume, HoldState::Unreadable).is_none());
        assert!(refused(HoldAction::Resume, HoldState::Scaling).is_some());
        assert!(HoldChange::Pause.binds_to_state());
        assert!(HoldChange::Hold { replicas: 1 }.binds_to_state());
        assert!(!HoldChange::Resume.binds_to_state());
    }
}
