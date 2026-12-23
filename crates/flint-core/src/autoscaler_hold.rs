//! Pause, hold and resume an autoscaler (#936, #938): which kinds have them, what their state
//! is, and what each change writes. One `Definition` per kind; a kind added here gets the actions
//! it lists, and the write path (`write_actions`) runs them through the write gate like any other
//! resource action.
//!
//! A KEDA ScaledObject is paused and held by KEDA's own annotations: `paused` stops scaling at
//! the current count, `paused-replicas` scales its workload to a count and stops there, and wins
//! when both are set. Resume removes both, and only them: anything else changed during a hold
//! (the held count included) is kept. Like every change here, it is bound to the pause its review
//! read: a pause or hold set since, by anyone, is a conflict, not removed unseen.
//!
//! KEDA versions read `paused` differently: up to 2.12 its mere presence pauses, later ones read
//! it with Go's `ParseBool` and pause on a value that is not a boolean. So any value but a false
//! pauses on every version, and a false is [`HoldState::Unreadable`]: what it does depends on the
//! version. Pause is refused on such a scaler; Resume removes the annotation.
//!
//! A HorizontalPodAutoscaler has no pause of its own: a hold sets its `minReplicas` and
//! `maxReplicas` to the count, and saves the range it had in [`HPA_HELD`], in the same write.
//! Holding a held one keeps the range saved first. Resume restores that range and removes the
//! annotation, unless the range changed during the hold: then it keeps the range and only removes
//! the annotation. The annotation is server data, read strictly: an HPA whose annotation Flint
//! can't read, or one a KEDA ScaledObject owns (hold the scaler instead), is refused every
//! action. A held HPA's minimum equals its maximum, so it is never reported as at its maximum.

use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::read::KindId;

/// KEDA's annotation that stops a ScaledObject scaling at its current count.
pub const KEDA_PAUSED: &str = "autoscaling.keda.sh/paused";

/// KEDA's annotation that scales a ScaledObject's workload to a count and stops there.
pub const KEDA_PAUSED_REPLICAS: &str = "autoscaling.keda.sh/paused-replicas";

/// The condition in which KEDA says a ScaledObject is paused.
pub(crate) const KEDA_PAUSED_CONDITION: &str = "Paused";

/// Flint's annotation on a held HorizontalPodAutoscaler: the range Resume restores and the count
/// held, as JSON (`{"minReplicas":2,"maxReplicas":10,"heldReplicas":3}`).
pub const HPA_HELD: &str = "flint.dev/held-replicas";

/// The longest [`HPA_HELD`] value read: three counts and their names fit well within it.
const HPA_HELD_MAX_LEN: usize = 128;

/// The largest count a saved hold keeps, held or saved: far past any real HPA, so a larger one
/// is not a value Flint wrote.
pub const MOST_SAVED: u32 = 100_000;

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

    fn verb(self) -> &'static str {
        match self {
            HoldChange::Pause => "pause",
            HoldChange::Hold { .. } => "hold",
            HoldChange::Resume => "resume",
        }
    }
}

/// A HorizontalPodAutoscaler's replica range. An unset `minReplicas` reads as 1, as Kubernetes
/// defaults it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplicaRange {
    pub min: u32,
    pub max: u32,
}

impl ReplicaRange {
    /// The count a range with equal ends holds at.
    pub fn fixed(self) -> Option<u32> {
        (self.min == self.max).then_some(self.min)
    }
}

/// What a hold saved on a HorizontalPodAutoscaler ([`HPA_HELD`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedHold {
    /// The range Resume restores.
    pub range: ReplicaRange,
    /// The count the latest hold set.
    pub held: u32,
}

impl SavedHold {
    /// Whether Resume restores [`SavedHold::range`] over `now`: only while `now` is the range the
    /// hold set. A range set another way during the hold is kept.
    pub fn restores(self, now: ReplicaRange) -> bool {
        now.fixed() == Some(self.held)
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
    /// A HorizontalPodAutoscaler's range now, and what a hold saved on it if it is held.
    Range {
        now: ReplicaRange,
        saved: Option<SavedHold>,
    },
    /// A HorizontalPodAutoscaler whose range or saved hold can't be read for certain.
    UnreadableRange,
    /// A HorizontalPodAutoscaler a KEDA ScaledObject runs: KEDA writes its range back.
    ScaledByKeda,
}

/// The workload an autoscaler's `scaleTargetRef` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaleTarget {
    pub kind: String,
    pub name: String,
}

/// What an autoscaler scales, as its object says, for a dialog to say. Nothing is decided on it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScaledWorkload {
    /// None when its `scaleTargetRef` names no kind and name.
    pub target: Option<ScaleTarget>,
    /// The replicas its status reports now. A KEDA ScaledObject's reports none, and Kubernetes
    /// leaves a count of 0 out of an HPA's.
    pub replicas: Option<u32>,
    /// KEDA's `Paused` condition is true. Its problems are not reported then, whatever its pause
    /// annotations say; the two differ while KEDA has not acted on a change of them yet.
    pub reports_paused: bool,
}

impl HoldState {
    /// Whether someone paused or held it. A state that can't be read for certain does not count:
    /// what it does is not known.
    pub fn is_held(self) -> bool {
        match self {
            Self::Paused | Self::Held(_) => true,
            Self::Range { saved, .. } => saved.is_some(),
            Self::Scaling | Self::Unreadable | Self::UnreadableRange | Self::ScaledByKeda => false,
        }
    }
}

/// The key under which a list row of a paused or held autoscaler carries it, beside its labels,
/// as [`crate::Row::hold`] reads it. Not a label: an object's own label of this name is dropped
/// from its row.
pub const ROW_HELD_KEY: &str = "flint:autoscaler-held";

/// What a list row says of a pause or hold. A list gives an HPA's metadata and not its range, so
/// a row says less than [`HoldState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowHold {
    /// KEDA keeps it at the count it had.
    Paused,
    /// KEDA keeps it at this count.
    Held(u32),
    /// A hold at this count is saved on the HPA. Its range may have been changed since.
    Saved(u32),
}

impl RowHold {
    pub(crate) fn to_row(self) -> String {
        match self {
            Self::Paused => "paused".to_owned(),
            Self::Held(count) => format!("held:{count}"),
            Self::Saved(count) => format!("saved:{count}"),
        }
    }

    pub(crate) fn from_row(text: &str) -> Option<Self> {
        if text == "paused" {
            return Some(Self::Paused);
        }
        let (how, count) = text.split_once(':')?;
        let count = count.parse().ok()?;
        match how {
            "held" => Some(Self::Held(count)),
            "saved" => Some(Self::Saved(count)),
            _ => None,
        }
    }

    /// The pause or hold of an object of the group and kind given, from its list metadata: its
    /// `annotation`s and its owners' kinds and API versions.
    pub(crate) fn of<'a>(
        group: Option<&str>,
        kind: &str,
        annotation: impl Fn(&str) -> Option<&'a str>,
        owners: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Option<Self> {
        match (group, kind) {
            (Some("keda.sh"), "ScaledObject") => {
                match keda_state_of(|name| annotation(name).map(Some)) {
                    HoldState::Paused => Some(Self::Paused),
                    HoldState::Held(count) => Some(Self::Held(count)),
                    _ => None,
                }
            }
            (Some("autoscaling"), "HorizontalPodAutoscaler") => {
                let saved = saved_hold_text(annotation(HPA_HELD)?)?;
                let by_keda = owners
                    .into_iter()
                    .any(|(kind, version)| is_keda_owner(kind, version));
                (!by_keda).then_some(Self::Saved(saved.held))
            }
            _ => None,
        }
    }
}

/// One kind's pause, hold and resume.
struct Definition {
    /// `plural.group`, as a [`KindId`] says it.
    kind: &'static str,
    /// What it offers, in menu order.
    actions: &'static [HoldAction],
    /// The least count it can hold at.
    least_held: u32,
    /// The most it can hold at.
    most_held: u32,
    /// The annotations its state is read from, which a change bound to the state binds to.
    annotations: &'static [&'static str],
    /// The `spec` fields its state is read from, bound as its annotations are.
    spec: &'static [&'static str],
    /// The kind its `scaleTargetRef` names when it says none.
    target_kind: Option<&'static str>,
    /// Where its status reports the target's replicas now, if it does.
    replicas: Option<&'static str>,
    /// Whether its status says it is paused ([`KEDA_PAUSED_CONDITION`]).
    reports_pause: bool,
    /// Its state, as an object of this kind says it.
    state: fn(&Value) -> HoldState,
    /// The JSON Merge Patch of `change` to an object in `from`, without the uid it is bound to:
    /// none when `from` gives nothing to write.
    patch: fn(HoldChange, HoldState) -> Option<Value>,
    /// The state `change` leaves an object in `from` in.
    after: fn(HoldChange, HoldState) -> Option<HoldState>,
}

const KEDA_SCALED_OBJECT: Definition = Definition {
    kind: "scaledobjects.keda.sh",
    actions: &[HoldAction::Pause, HoldAction::Hold, HoldAction::Resume],
    least_held: 0,
    // KEDA reads the count as an `int32`.
    most_held: i32::MAX as u32,
    annotations: &[KEDA_PAUSED, KEDA_PAUSED_REPLICAS],
    spec: &[],
    target_kind: Some("Deployment"),
    replicas: None,
    reports_pause: true,
    state: keda_state,
    patch: keda_patch,
    after: keda_after,
};

const HORIZONTAL_POD_AUTOSCALER: Definition = Definition {
    kind: "horizontalpodautoscalers.autoscaling",
    actions: &[HoldAction::Hold, HoldAction::Resume],
    // `maxReplicas` is at least 1.
    least_held: 1,
    most_held: MOST_SAVED,
    annotations: &[HPA_HELD],
    spec: &["minReplicas", "maxReplicas"],
    target_kind: None,
    replicas: Some("/status/currentReplicas"),
    reports_pause: false,
    state: hpa_state,
    patch: hpa_patch,
    after: hpa_after,
};

const DEFINITIONS: [Definition; 2] = [KEDA_SCALED_OBJECT, HORIZONTAL_POD_AUTOSCALER];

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

/// What `object`, of `kind`, scales: nothing known for a kind without these actions.
pub fn workload(kind: &KindId, object: &Value) -> ScaledWorkload {
    let Some(definition) = definition(kind) else {
        return ScaledWorkload::default();
    };
    let named = |field: &str| {
        object
            .pointer("/spec/scaleTargetRef")
            .and_then(|target| target.get(field))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let target = named("kind")
        .or(definition.target_kind)
        .zip(named("name"))
        .map(|(kind, name)| ScaleTarget {
            kind: kind.to_owned(),
            name: name.to_owned(),
        });
    let replicas = definition
        .replicas
        .and_then(|at| object.pointer(at)?.as_i64())
        .and_then(count);
    ScaledWorkload {
        target,
        replicas,
        reports_paused: definition.reports_pause && reports_paused(object),
    }
}

/// Whether the `Paused` condition of `object`, a KEDA ScaledObject, is true.
pub(crate) fn reports_paused(object: &Value) -> bool {
    object
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .is_some_and(|conditions| {
            conditions.iter().any(|condition| {
                let is = |field: &str, value| {
                    condition.get(field).and_then(Value::as_str) == Some(value)
                };
                is("type", KEDA_PAUSED_CONDITION) && is("status", "True")
            })
        })
}

/// The counts objects of `kind` can be held at: what a dialog asking for one says.
pub fn held_counts(kind: &KindId) -> Option<RangeInclusive<u32>> {
    definition(kind).map(|d| d.least_held..=d.most_held)
}

/// Why an object of `kind` can't be held at `replicas`, if it can't, whatever its state: the
/// whole message, which the count's dialog and the review both say.
pub fn count_refused(kind: &KindId, replicas: u32) -> Option<String> {
    let counts = held_counts(kind)?;
    if counts.contains(&replicas) {
        return None;
    }
    let instead = if replicas < *counts.start() {
        ", so scale its workload to go lower"
    } else {
        ""
    };
    Some(format!(
        "Can't hold it: it holds from {} to {} replicas{instead}.",
        counts.start(),
        counts.end()
    ))
}

/// Why a pause over a pause annotation whose effect is not known is refused: it would hide
/// that annotation's effect rather than replace it knowingly.
pub const UNREADABLE_PAUSE: &str = "has a pause annotation that does not say for certain whether KEDA pauses it: Resume removes it";

/// Why nothing is offered on an HPA whose range or saved hold can't be read.
pub const UNREADABLE_RANGE: &str = "has a replica range or a saved hold (flint.dev/held-replicas) that can't be read for certain: correct or remove it in its YAML";

/// Why nothing is offered on an HPA a KEDA ScaledObject runs.
pub const SCALED_BY_KEDA: &str =
    "is run by a KEDA ScaledObject, which writes its range back: hold the ScaledObject instead";

/// Why Resume is not offered on a ScaledObject KEDA reports paused with no pause annotation on it.
const PAUSED_BY_STATUS: &str =
    "has no pause annotation for Resume to remove, though KEDA reports it paused";

/// Why `action` is not offered on an object in `state`, before any count is asked for, after
/// the object's name: it would change nothing, it is a pause over [`HoldState::Unreadable`], or
/// it is an HPA that can't be read for certain or that KEDA runs.
pub fn refused(action: HoldAction, state: HoldState) -> Option<&'static str> {
    match (action, state) {
        (_, HoldState::ScaledByKeda) => Some(SCALED_BY_KEDA),
        (_, HoldState::UnreadableRange) => Some(UNREADABLE_RANGE),
        (HoldAction::Pause, HoldState::Paused) => Some("is paused already"),
        (HoldAction::Pause, HoldState::Unreadable) => Some(UNREADABLE_PAUSE),
        (HoldAction::Pause, HoldState::Range { .. }) => Some("has no pause: hold it instead"),
        (HoldAction::Resume, HoldState::Scaling) => Some("is not paused or held"),
        (HoldAction::Resume, HoldState::Range { saved: None, .. }) => Some("is not held"),
        _ => None,
    }
}

/// Why Resume has nothing to do on an object in `state`, after its name, where [`refused`] would
/// say that it is not paused though KEDA, by `workload`, reports it paused.
pub fn paused_by_status(
    action: HoldAction,
    state: HoldState,
    workload: &ScaledWorkload,
) -> Option<&'static str> {
    (action == HoldAction::Resume && state == HoldState::Scaling && workload.reports_paused)
        .then_some(PAUSED_BY_STATUS)
}

/// Why `change` does nothing to an object in `state`, if it does nothing.
pub(crate) fn no_change(change: HoldChange, state: HoldState) -> Option<String> {
    match (change, state) {
        (HoldChange::Pause, HoldState::Paused) => Some("it is paused already".to_owned()),
        (HoldChange::Hold { replicas }, HoldState::Held(held)) if replicas == held => {
            Some(format!("it is held at {held} replicas already"))
        }
        (HoldChange::Hold { replicas }, HoldState::Range { now, saved })
            if now.fixed() == Some(replicas)
                && saved.is_none_or(|saved| saved.held == replicas) =>
        {
            Some(match saved {
                Some(_) => format!("it is held at {replicas} replicas already"),
                None => format!("its minimum and maximum are {replicas} replicas already"),
            })
        }
        (HoldChange::Resume, HoldState::Scaling) => Some("it is not paused or held".to_owned()),
        (HoldChange::Resume, HoldState::Range { saved: None, .. }) => {
            Some("it is not held".to_owned())
        }
        _ => None,
    }
}

/// Why `change` to an object of `kind` in `from` is refused, if it is, as the whole message: a
/// count this kind can't hold at, or what [`refused`] says.
pub(crate) fn invalid(kind: &KindId, change: HoldChange, from: HoldState) -> Option<String> {
    definition(kind)?;
    if let HoldChange::Hold { replicas } = change
        && let Some(why) = count_refused(kind, replicas)
    {
        return Some(why);
    }
    let why = match (change, from) {
        // The range a first hold saves must be one a saved hold keeps.
        (HoldChange::Hold { .. }, HoldState::Range { now, saved: None })
            if now.max > MOST_SAVED =>
        {
            format!("its maximum is over {MOST_SAVED} replicas, more than a saved hold keeps")
        }
        _ => format!("it {}", refused(change.action(), from)?),
    };
    Some(format!("Can't {} it: {why}.", change.verb()))
}

/// What a review of a change to `live`, of `kind`, binds the change to, exactly as read: the
/// scale target (a retargeted autoscaler would hold another workload), and the raw annotations
/// and `spec` fields its state is read from, so two values that read alike are still told apart.
/// Every change is bound to the state: a pause or a hold replaces what it reviewed, an HPA's
/// resume writes what its reviewed state says, and a KEDA resume must not remove a pause or hold
/// set after its review. None for a kind without these actions.
pub(crate) fn binding(kind: &KindId, live: &Value) -> Option<Value> {
    let definition = definition(kind)?;
    let read = |value: Option<&Value>| value.cloned().unwrap_or(Value::Null);
    let mut bound = json!({"scaleTargetRef": read(live.pointer("/spec/scaleTargetRef"))});
    for name in definition.annotations {
        bound["annotations"][*name] = read(annotation(live, name));
    }
    for field in definition.spec {
        bound["spec"][*field] = read(live.get("spec").and_then(|spec| spec.get(*field)));
    }
    Some(bound)
}

/// The JSON Merge Patch of `change` to `live`, of `kind`, bound to the object's `uid`: none for
/// a kind without these actions, or a state that gives nothing to write.
pub(crate) fn patch(kind: &KindId, uid: &str, change: HoldChange, live: &Value) -> Option<Value> {
    let definition = definition(kind)?;
    let mut patch = (definition.patch)(change, (definition.state)(live))?;
    patch["metadata"]["uid"] = uid.into();
    Some(patch)
}

/// Whether the cluster kept `change` to an object of `kind` in `from`: `written` is in the
/// state the change leaves, and has every value the patch sent, a removed one absent. A webhook
/// putting back an annotation the state does not read first (`paused` under `paused-replicas`)
/// is caught too.
pub(crate) fn kept(kind: &KindId, change: HoldChange, from: HoldState, written: &Value) -> bool {
    let Some(definition) = definition(kind) else {
        return false;
    };
    let Some(sent) = (definition.patch)(change, from) else {
        return false;
    };
    (definition.after)(change, from) == Some((definition.state)(written)) && applied(&sent, written)
}

/// Whether `written` holds every leaf of the merge patch `sent`: its value, or nothing for a
/// null.
fn applied(sent: &Value, written: &Value) -> bool {
    match sent {
        Value::Object(fields) => fields.iter().all(|(name, value)| match value {
            Value::Null => written.get(name).is_none_or(Value::is_null),
            Value::Object(_) => applied(value, written.get(name).unwrap_or(&Value::Null)),
            _ => written.get(name) == Some(value),
        }),
        _ => written == sent,
    }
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
fn keda_patch(change: HoldChange, _from: HoldState) -> Option<Value> {
    let (paused, replicas) = match change {
        HoldChange::Pause => (Value::from("true"), Value::Null),
        HoldChange::Hold { replicas } => (Value::Null, replicas.to_string().into()),
        HoldChange::Resume => (Value::Null, Value::Null),
    };
    Some(json!({
        "metadata": {
            "annotations": {
                KEDA_PAUSED: paused,
                KEDA_PAUSED_REPLICAS: replicas,
            }
        }
    }))
}

fn keda_after(change: HoldChange, _from: HoldState) -> Option<HoldState> {
    Some(match change {
        HoldChange::Pause => HoldState::Paused,
        HoldChange::Hold { replicas } => HoldState::Held(replicas),
        HoldChange::Resume => HoldState::Scaling,
    })
}

/// [`HPA_HELD`] as written and read: every field required, none other allowed.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct HeldRecord {
    min_replicas: i64,
    max_replicas: i64,
    held_replicas: i64,
}

impl HeldRecord {
    fn of(saved: SavedHold) -> Self {
        HeldRecord {
            min_replicas: saved.range.min.into(),
            max_replicas: saved.range.max.into(),
            held_replicas: saved.held.into(),
        }
    }

    /// As Flint writes it: counts of 0 to [`MOST_SAVED`], a maximum and a held count of 1 or
    /// more, and a minimum no larger than the maximum.
    fn saved(&self) -> Option<SavedHold> {
        let saved = |n: i64| count(n).filter(|n| *n <= MOST_SAVED);
        let range = ReplicaRange {
            min: saved(self.min_replicas)?,
            max: saved(self.max_replicas)?,
        };
        let held = saved(self.held_replicas)?;
        (range.max >= 1 && range.min <= range.max && held >= 1).then_some(SavedHold { range, held })
    }
}

/// `n` as a count Kubernetes keeps: an `int32` of 0 or more.
fn count(n: i64) -> Option<u32> {
    i32::try_from(n).ok().and_then(|n| u32::try_from(n).ok())
}

/// A saved hold, strictly: a string of at most [`HPA_HELD_MAX_LEN`] bytes holding exactly a
/// [`HeldRecord`] an HPA could have. Anything else is not read.
fn saved_hold(value: &Value) -> Option<SavedHold> {
    saved_hold_text(value.as_str()?)
}

fn saved_hold_text(text: &str) -> Option<SavedHold> {
    if text.len() > HPA_HELD_MAX_LEN {
        return None;
    }
    serde_json::from_str::<HeldRecord>(text).ok()?.saved()
}

/// An HPA's range: `maxReplicas` of 1 or more, `minReplicas` 1 when unset, both counts, and
/// the minimum no larger than the maximum.
fn replica_range(object: &Value) -> Option<ReplicaRange> {
    let spec = object.get("spec")?;
    let max = spec.get("maxReplicas")?.as_i64().and_then(count)?;
    let min = match spec.get("minReplicas") {
        None | Some(Value::Null) => 1,
        Some(min) => min.as_i64().and_then(count)?,
    };
    (max >= 1 && min <= max).then_some(ReplicaRange { min, max })
}

/// Whether a KEDA ScaledObject runs this HPA: KEDA sets itself as its owner. Labels are not
/// read: anyone can set them, and an owner reference is what KEDA reconciles by.
fn scaled_by_keda(object: &Value) -> bool {
    object
        .pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .is_some_and(|owners| {
            owners.iter().any(|owner| {
                let text = |field: &str| owner.get(field).and_then(Value::as_str);
                is_keda_owner(
                    text("kind").unwrap_or_default(),
                    text("apiVersion").unwrap_or_default(),
                )
            })
        })
}

fn is_keda_owner(kind: &str, api_version: &str) -> bool {
    kind == "ScaledObject" && api_version.starts_with("keda.sh/")
}

fn hpa_state(object: &Value) -> HoldState {
    if scaled_by_keda(object) {
        return HoldState::ScaledByKeda;
    }
    let Some(now) = replica_range(object) else {
        return HoldState::UnreadableRange;
    };
    match annotation(object, HPA_HELD).map(saved_hold) {
        None => HoldState::Range { now, saved: None },
        Some(Some(saved)) => HoldState::Range {
            now,
            saved: Some(saved),
        },
        Some(None) => HoldState::UnreadableRange,
    }
}

/// The hold a hold at `replicas` saves on an HPA at `now`: the range saved first if it is held
/// already.
fn hpa_saved(replicas: u32, now: ReplicaRange, saved: Option<SavedHold>) -> SavedHold {
    SavedHold {
        range: saved.map_or(now, |saved| saved.range),
        held: replicas,
    }
}

/// A hold sets both ends of the range and saves the hold; a resume restores the saved range while
/// the hold's is set ([`SavedHold::restores`]), and removes the annotation either way. Nothing for
/// a pause, which an HPA has not, or a state that is not a readable range.
fn hpa_patch(change: HoldChange, from: HoldState) -> Option<Value> {
    let HoldState::Range { now, saved } = from else {
        return None;
    };
    match change {
        HoldChange::Pause => None,
        HoldChange::Hold { replicas } => {
            let record = HeldRecord::of(hpa_saved(replicas, now, saved));
            Some(json!({
                "metadata": {"annotations": {HPA_HELD: serde_json::to_string(&record).ok()?}},
                "spec": {"minReplicas": replicas, "maxReplicas": replicas},
            }))
        }
        HoldChange::Resume => {
            let saved = saved?;
            let mut patch = json!({"metadata": {"annotations": {HPA_HELD: null}}});
            if saved.restores(now) {
                patch["spec"] =
                    json!({"minReplicas": saved.range.min, "maxReplicas": saved.range.max});
            }
            Some(patch)
        }
    }
}

fn hpa_after(change: HoldChange, from: HoldState) -> Option<HoldState> {
    let HoldState::Range { now, saved } = from else {
        return None;
    };
    match change {
        HoldChange::Pause => None,
        HoldChange::Hold { replicas } => Some(HoldState::Range {
            now: ReplicaRange {
                min: replicas,
                max: replicas,
            },
            saved: Some(hpa_saved(replicas, now, saved)),
        }),
        HoldChange::Resume => {
            let saved = saved?;
            Some(HoldState::Range {
                now: if saved.restores(now) {
                    saved.range
                } else {
                    now
                },
                saved: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scaled_objects() -> KindId {
        KindId::new("keda.sh", "scaledobjects")
    }

    fn hpas() -> KindId {
        KindId::new("autoscaling", "horizontalpodautoscalers")
    }

    fn with(annotations: Value) -> Value {
        json!({"metadata": {"name": "web", "annotations": annotations}})
    }

    // covers #1427: the workload an autoscaler scales is its scaleTargetRef's, a Deployment where
    // KEDA's says no kind; only an HPA's status reports a count, and none is made up.
    #[test]
    fn the_workload_scaled_is_read_from_the_target_and_the_status() {
        let target = |kind: &str, name: &str| {
            Some(ScaleTarget {
                kind: kind.to_owned(),
                name: name.to_owned(),
            })
        };
        let keda = json!({"spec": {"scaleTargetRef": {"name": "checkout"}},
                          "status": {"originalReplicaCount": 4}});
        assert_eq!(
            workload(&scaled_objects(), &keda),
            ScaledWorkload {
                target: target("Deployment", "checkout"),
                ..ScaledWorkload::default()
            }
        );
        let condition = |type_: &str, status: &str| {
            json!({"status": {"conditions": [{"type": "Ready", "status": "True"},
                                             {"type": type_, "status": status}]}})
        };
        let paused = |object: &Value| workload(&scaled_objects(), object).reports_paused;
        assert!(paused(&condition("Paused", "True")));
        assert!(!paused(&condition("Paused", "False")));
        assert!(!paused(&condition("Fallback", "True")));
        assert!(!workload(&hpas(), &condition("Paused", "True")).reports_paused);
        let hpa = |status: Value| {
            json!({"spec": {"scaleTargetRef": {"kind": "StatefulSet", "name": "db"}},
                   "status": status})
        };
        for (status, replicas) in [
            (json!({"currentReplicas": 4}), Some(4)),
            (json!({"currentReplicas": 0}), Some(0)),
            (json!({"desiredReplicas": 4}), None),
            (json!({"currentReplicas": -1}), None),
        ] {
            assert_eq!(
                workload(&hpas(), &hpa(status)),
                ScaledWorkload {
                    target: target("StatefulSet", "db"),
                    replicas,
                    ..ScaledWorkload::default()
                }
            );
        }
        // An HPA's target must name its kind: none is assumed.
        let unnamed = json!({"spec": {"scaleTargetRef": {"name": "db"}}});
        assert_eq!(workload(&hpas(), &unnamed), ScaledWorkload::default());
    }

    #[test]
    fn a_row_says_the_pause_or_hold_its_metadata_shows() {
        let of = |group, kind, name: &'static str, value: &'static str| {
            RowHold::of(Some(group), kind, |key| (key == name).then_some(value), [])
        };
        let scaled = |name, value| of("keda.sh", "ScaledObject", name, value);
        assert_eq!(scaled(KEDA_PAUSED, "true"), Some(RowHold::Paused));
        assert_eq!(scaled(KEDA_PAUSED_REPLICAS, "0"), Some(RowHold::Held(0)));
        // What a false does depends on the KEDA version, so it is not said to hold.
        assert_eq!(scaled(KEDA_PAUSED, "false"), None);
        let saved = r#"{"minReplicas":2,"maxReplicas":10,"heldReplicas":3}"#;
        let hpa = |value| of("autoscaling", "HorizontalPodAutoscaler", HPA_HELD, value);
        assert_eq!(hpa(saved), Some(RowHold::Saved(3)));
        assert_eq!(hpa("3"), None);
        assert_eq!(of("apps", "Deployment", HPA_HELD, saved), None);
        let owned = RowHold::of(
            Some("autoscaling"),
            "HorizontalPodAutoscaler",
            |_| Some(saved),
            [("ScaledObject", "keda.sh/v1alpha1")],
        );
        assert_eq!(owned, None, "KEDA writes its range back");
        for hold in [RowHold::Paused, RowHold::Held(4), RowHold::Saved(7)] {
            assert_eq!(RowHold::from_row(&hold.to_row()), Some(hold));
        }
        assert_eq!(RowHold::from_row("held:many"), None);
    }

    #[test]
    fn scaled_objects_and_hpas_offer_them() {
        assert_eq!(
            offered(&scaled_objects()),
            [HoldAction::Pause, HoldAction::Hold, HoldAction::Resume]
        );
        assert_eq!(offered(&hpas()), [HoldAction::Hold, HoldAction::Resume]);
        for kind in [
            KindId::new("keda.sh", "scaledjobs"),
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
        let from = HoldState::Scaling;
        assert!(kept(&kind, HoldChange::Hold { replicas: 4 }, from, &held));
        assert!(!kept(&kind, HoldChange::Hold { replicas: 5 }, from, &held));
        assert!(!kept(&kind, HoldChange::Resume, from, &held));
        assert!(kept(&kind, HoldChange::Resume, from, &with(json!({}))));
        assert!(kept(
            &kind,
            HoldChange::Pause,
            from,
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
        let reported = ScaledWorkload {
            reports_paused: true,
            ..ScaledWorkload::default()
        };
        let by_status = |action, state| paused_by_status(action, state, &reported);
        assert!(by_status(HoldAction::Resume, HoldState::Scaling).is_some());
        assert_eq!(by_status(HoldAction::Resume, HoldState::Paused), None);
        assert_eq!(by_status(HoldAction::Pause, HoldState::Scaling), None);
        assert_eq!(
            refused(HoldAction::Pause, HoldState::Unreadable),
            Some(UNREADABLE_PAUSE)
        );
        assert!(refused(HoldAction::Pause, HoldState::Paused).is_some());
        assert!(refused(HoldAction::Pause, HoldState::Held(2)).is_none());
        assert!(refused(HoldAction::Hold, HoldState::Unreadable).is_none());
        assert!(refused(HoldAction::Resume, HoldState::Unreadable).is_none());
        assert!(refused(HoldAction::Resume, HoldState::Scaling).is_some());
    }

    fn hpa(min: Option<i64>, max: i64, annotations: Value) -> Value {
        let mut spec = json!({"maxReplicas": max, "scaleTargetRef": {"name": "web"}});
        if let Some(min) = min {
            spec["minReplicas"] = min.into();
        }
        json!({"metadata": {"name": "web", "annotations": annotations}, "spec": spec})
    }

    fn range(min: u32, max: u32) -> ReplicaRange {
        ReplicaRange { min, max }
    }

    fn saved(min: u32, max: u32, held: u32) -> SavedHold {
        SavedHold {
            range: range(min, max),
            held,
        }
    }

    fn record(min: i64, max: i64, held: i64) -> String {
        format!(r#"{{"minReplicas":{min},"maxReplicas":{max},"heldReplicas":{held}}}"#)
    }

    // covers UP-135: an HPA's range is read as Kubernetes defaults it, and its saved hold
    // strictly: anything but exactly the three counts an HPA could have is not read, so neither
    // Hold nor Resume is offered over it.
    #[test]
    fn an_hpas_saved_hold_is_read_strictly() {
        let read = |object: Value| state(&hpas(), &object).unwrap();
        assert_eq!(
            read(hpa(None, 10, json!({}))),
            HoldState::Range {
                now: range(1, 10),
                saved: None
            }
        );
        assert_eq!(
            read(hpa(Some(3), 3, json!({HPA_HELD: record(2, 10, 3)}))),
            HoldState::Range {
                now: range(3, 3),
                saved: Some(saved(2, 10, 3)),
            }
        );
        assert_eq!(
            read(hpa(Some(0), 4, json!({HPA_HELD: record(0, 4, 1)}))),
            HoldState::Range {
                now: range(0, 4),
                saved: Some(saved(0, 4, 1)),
            }
        );
        let long = format!(
            r#"{{"minReplicas":2,"maxReplicas":10,"heldReplicas":3{}}}"#,
            " ".repeat(HPA_HELD_MAX_LEN)
        );
        for bad in [
            json!(record(2, 10, 0)),
            json!(record(11, 10, 3)),
            json!(record(2, 0, 3)),
            json!(record(-1, 10, 3)),
            json!(record(2, 2_147_483_648, 3)),
            json!(r#"{"minReplicas":2,"maxReplicas":10}"#),
            json!(r#"{"minReplicas":2,"maxReplicas":10,"heldReplicas":3,"x":1}"#),
            json!(r#"{"minReplicas":"2","maxReplicas":10,"heldReplicas":3}"#),
            json!(r#"{"minReplicas":2.5,"maxReplicas":10,"heldReplicas":3}"#),
            json!("2-10"),
            json!(""),
            json!(long),
            json!(3),
            Value::Null,
        ] {
            assert_eq!(
                read(hpa(Some(3), 3, json!({HPA_HELD: bad}))),
                HoldState::UnreadableRange,
                "{bad}"
            );
        }
        for spec in [
            json!({}),
            json!({"maxReplicas": 0}),
            json!({"maxReplicas": "3"}),
        ] {
            let object = json!({"metadata": {"name": "web"}, "spec": spec});
            assert_eq!(read(object), HoldState::UnreadableRange, "{spec}");
        }
        assert_eq!(read(hpa(Some(5), 3, json!({}))), HoldState::UnreadableRange);
        for action in [HoldAction::Hold, HoldAction::Resume] {
            assert_eq!(
                refused(action, HoldState::UnreadableRange),
                Some(UNREADABLE_RANGE)
            );
        }
    }

    // covers UP-135: an HPA a KEDA ScaledObject owns is refused every action; a label alone is
    // not read.
    #[test]
    fn an_hpa_run_by_keda_is_refused() {
        let owned = json!({
            "metadata": {"name": "keda-hpa-web", "ownerReferences": [{
                "apiVersion": "keda.sh/v1alpha1", "kind": "ScaledObject", "name": "web",
                "uid": "u",
            }]},
            "spec": {"minReplicas": 1, "maxReplicas": 5},
        });
        let labelled = json!({
            "metadata": {"name": "keda-hpa-web", "labels": {"scaledobject.keda.sh/name": "web"}},
            "spec": {"minReplicas": 1, "maxReplicas": 5},
        });
        let other_owner = json!({
            "metadata": {"name": "web", "ownerReferences": [{
                "apiVersion": "example.com/v1", "kind": "ScaledObject", "name": "web", "uid": "u",
            }]},
            "spec": {"minReplicas": 1, "maxReplicas": 5},
        });
        assert_eq!(state(&hpas(), &owned), Some(HoldState::ScaledByKeda));
        assert!(
            matches!(state(&hpas(), &labelled), Some(HoldState::Range { .. })),
            "a label alone is not KEDA's"
        );
        assert!(matches!(
            state(&hpas(), &other_owner),
            Some(HoldState::Range { .. })
        ));
        for action in [HoldAction::Hold, HoldAction::Resume] {
            assert_eq!(
                refused(action, HoldState::ScaledByKeda),
                Some(SCALED_BY_KEDA)
            );
        }
        let why = invalid(
            &hpas(),
            HoldChange::Hold { replicas: 2 },
            HoldState::ScaledByKeda,
        )
        .unwrap();
        assert!(
            why.starts_with("Can't hold it: it is run by a KEDA"),
            "{why}"
        );
    }

    // covers UP-135: a hold sets both ends and saves the range, keeping the one saved first on a
    // held HPA; a resume restores it while the hold's range is set, and otherwise only removes
    // the annotation.
    #[test]
    fn an_hpas_hold_and_resume_write_its_range_and_annotation() {
        let kind = hpas();
        let scaling = hpa(Some(2), 10, json!({"keep": "me"}));
        assert_eq!(
            patch(&kind, "uid-1", HoldChange::Hold { replicas: 3 }, &scaling),
            Some(json!({
                "metadata": {"uid": "uid-1", "annotations": {HPA_HELD: record(2, 10, 3)}},
                "spec": {"minReplicas": 3, "maxReplicas": 3},
            }))
        );
        let held = hpa(Some(3), 3, json!({HPA_HELD: record(2, 10, 3)}));
        assert_eq!(
            patch(&kind, "uid-1", HoldChange::Hold { replicas: 5 }, &held),
            Some(json!({
                "metadata": {"uid": "uid-1", "annotations": {HPA_HELD: record(2, 10, 5)}},
                "spec": {"minReplicas": 5, "maxReplicas": 5},
            })),
            "a second hold keeps the range saved first"
        );
        assert_eq!(
            patch(&kind, "uid-1", HoldChange::Resume, &held),
            Some(json!({
                "metadata": {"uid": "uid-1", "annotations": {HPA_HELD: null}},
                "spec": {"minReplicas": 2, "maxReplicas": 10},
            }))
        );
        let changed = hpa(Some(1), 4, json!({HPA_HELD: record(2, 10, 3)}));
        assert_eq!(
            patch(&kind, "uid-1", HoldChange::Resume, &changed),
            Some(json!({"metadata": {"uid": "uid-1", "annotations": {HPA_HELD: null}}})),
            "a range changed during the hold is kept"
        );
        let refixed = hpa(Some(4), 4, json!({HPA_HELD: record(2, 10, 3)}));
        assert_eq!(
            patch(&kind, "uid-1", HoldChange::Resume, &refixed),
            Some(json!({"metadata": {"uid": "uid-1", "annotations": {HPA_HELD: null}}})),
            "so is one fixed at another count"
        );
        assert_eq!(patch(&kind, "uid-1", HoldChange::Pause, &held), None);
        assert_eq!(patch(&kind, "uid-1", HoldChange::Resume, &scaling), None);
        let bad = hpa(Some(3), 3, json!({HPA_HELD: "x"}));
        let hold = HoldChange::Hold { replicas: 2 };
        assert_eq!(patch(&kind, "uid-1", hold, &bad), None);
        assert_eq!(patch(&kind, "uid-1", HoldChange::Resume, &bad), None);
    }

    // covers UP-135: the cluster kept a hold or a resume when the written HPA has the range and
    // the saved hold the change leaves.
    #[test]
    fn an_hpa_change_is_kept_when_written_as_sent() {
        let kind = hpas();
        let from = HoldState::Range {
            now: range(2, 10),
            saved: None,
        };
        let hold = HoldChange::Hold { replicas: 3 };
        let saved_hold = json!({HPA_HELD: record(2, 10, 3)});
        assert!(kept(
            &kind,
            hold,
            from,
            &hpa(Some(3), 3, saved_hold.clone())
        ));
        assert!(!kept(&kind, hold, from, &hpa(Some(3), 3, json!({}))));
        assert!(!kept(&kind, hold, from, &hpa(Some(2), 10, saved_hold)));
        let held = HoldState::Range {
            now: range(3, 3),
            saved: Some(saved(2, 10, 3)),
        };
        let resume = HoldChange::Resume;
        assert!(kept(&kind, resume, held, &hpa(Some(2), 10, json!({}))));
        assert!(!kept(&kind, resume, held, &hpa(Some(3), 3, json!({}))));
        let changed = HoldState::Range {
            now: range(1, 4),
            saved: Some(saved(2, 10, 3)),
        };
        assert!(kept(&kind, resume, changed, &hpa(Some(1), 4, json!({}))));
    }

    // covers UP-135: a hold to the range already fixed, or a resume of an HPA not held, changes
    // nothing; an HPA has no pause, and holds at 1 replica or more.
    #[test]
    fn an_hpa_change_that_does_nothing_or_cannot_be_is_refused() {
        let kind = hpas();
        let fixed = HoldState::Range {
            now: range(3, 3),
            saved: None,
        };
        let held = HoldState::Range {
            now: range(3, 3),
            saved: Some(saved(2, 10, 3)),
        };
        let refixed = HoldState::Range {
            now: range(4, 4),
            saved: Some(saved(2, 10, 3)),
        };
        assert!(no_change(HoldChange::Hold { replicas: 3 }, fixed).is_some());
        assert!(no_change(HoldChange::Hold { replicas: 3 }, held).is_some());
        assert!(no_change(HoldChange::Hold { replicas: 4 }, held).is_none());
        assert!(no_change(HoldChange::Hold { replicas: 4 }, refixed).is_none());
        assert!(no_change(HoldChange::Resume, fixed).is_some());
        assert!(no_change(HoldChange::Resume, held).is_none());
        assert_eq!(refused(HoldAction::Resume, fixed), Some("is not held"));
        assert!(refused(HoldAction::Resume, held).is_none());
        assert!(refused(HoldAction::Hold, held).is_none());
        assert!(refused(HoldAction::Pause, fixed).is_some());
        assert_eq!(
            invalid(&kind, HoldChange::Hold { replicas: 0 }, fixed).as_deref(),
            Some(
                "Can't hold it: it holds from 1 to 100000 replicas, so scale its workload to go \
                 lower."
            )
        );
        assert_eq!(
            invalid(&kind, HoldChange::Hold { replicas: 1 }, fixed),
            None
        );
        let keda = scaled_objects();
        let zero = HoldChange::Hold { replicas: 0 };
        assert_eq!(invalid(&keda, zero, HoldState::Scaling), None);
        let over = HoldChange::Hold {
            replicas: MOST_SAVED + 1,
        };
        assert_eq!(
            invalid(&kind, over, fixed).as_deref(),
            Some("Can't hold it: it holds from 1 to 100000 replicas.")
        );
        // The count's dialog refuses the same counts, in the same words.
        assert_eq!(held_counts(&kind), Some(1..=MOST_SAVED));
        assert_eq!(count_refused(&kind, 1), None);
        assert_eq!(count_refused(&kind, MOST_SAVED), None);
        for replicas in [0, MOST_SAVED + 1] {
            assert_eq!(
                count_refused(&kind, replicas),
                invalid(&kind, HoldChange::Hold { replicas }, fixed)
            );
        }
        assert_eq!(count_refused(&scaled_objects(), 0), None);
        let huge = HoldState::Range {
            now: range(1, MOST_SAVED + 1),
            saved: None,
        };
        assert!(invalid(&kind, HoldChange::Hold { replicas: 2 }, huge).is_some());
        assert!(invalid(&keda, over, HoldState::Scaling).is_none());
    }

    // covers UP-135: a saved count past MOST_SAVED is not one Flint wrote, and is not read.
    #[test]
    fn a_saved_hold_past_the_cap_is_not_read() {
        let cap = i64::from(MOST_SAVED);
        let read = |min, max, held| {
            state(
                &hpas(),
                &hpa(Some(3), 3, json!({HPA_HELD: record(min, max, held)})),
            )
        };
        assert!(matches!(read(2, cap, 3), Some(HoldState::Range { .. })));
        for (min, max, held) in [(2, cap + 1, 3), (2, 10, cap + 1)] {
            assert_eq!(read(min, max, held), Some(HoldState::UnreadableRange));
        }
    }

    // covers UP-134, UP-135: a review binds every change, a KEDA resume included, to the scale
    // target and to the raw annotations and range it read: two pauses that read alike
    // (`paused: "false"` and `"0"`) bind differently, and a hold set since a resume's review no
    // longer matches it.
    #[test]
    fn a_review_binds_the_target_and_the_raw_pause() {
        let keda = scaled_objects();
        let object = |annotations: Value, target: &str| {
            json!({"metadata": {"annotations": annotations},
                   "spec": {"scaleTargetRef": {"name": target}, "minReplicas": 2,
                            "maxReplicas": 10}})
        };
        let falsy = object(json!({KEDA_PAUSED: "false"}), "web");
        let zero = object(json!({KEDA_PAUSED: "0"}), "web");
        assert_eq!(state(&keda, &falsy), state(&keda, &zero));
        assert_ne!(binding(&keda, &falsy), binding(&keda, &zero));
        assert_eq!(
            binding(&keda, &falsy),
            Some(json!({
                "scaleTargetRef": {"name": "web"},
                "annotations": {KEDA_PAUSED: "false", KEDA_PAUSED_REPLICAS: null},
            }))
        );
        let retargeted = object(json!({KEDA_PAUSED: "false"}), "other");
        assert_ne!(binding(&keda, &falsy), binding(&keda, &retargeted));
        let paused = object(json!({KEDA_PAUSED: "true"}), "web");
        let held_since = object(json!({KEDA_PAUSED_REPLICAS: "0"}), "web");
        assert_ne!(binding(&keda, &paused), binding(&keda, &held_since));
        let held = object(json!({HPA_HELD: record(2, 10, 3)}), "web");
        assert_eq!(
            binding(&hpas(), &held),
            Some(json!({
                "scaleTargetRef": {"name": "web"},
                "annotations": {HPA_HELD: record(2, 10, 3)},
                "spec": {"minReplicas": 2, "maxReplicas": 10},
            }))
        );
        assert_eq!(binding(&KindId::new("apps", "deployments"), &held), None);
    }

    // covers UP-134: a change is kept only with every annotation as sent: `paused` put back
    // under the `paused-replicas` that masks it is not a kept hold.
    #[test]
    fn a_change_is_kept_only_as_sent() {
        let kind = scaled_objects();
        let hold = HoldChange::Hold { replicas: 2 };
        let masked = with(json!({KEDA_PAUSED_REPLICAS: "2", KEDA_PAUSED: "true"}));
        assert_eq!(state(&kind, &masked), Some(HoldState::Held(2)));
        assert!(!kept(&kind, hold, HoldState::Paused, &masked));
        let clean = with(json!({KEDA_PAUSED_REPLICAS: "2", "other": "x"}));
        assert!(kept(&kind, hold, HoldState::Paused, &clean));
    }
}
