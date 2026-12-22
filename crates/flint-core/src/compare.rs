//! Compares one object across clusters (#449), matched by kind, namespace and name.
//!
//! Only reads what a front end already fetched: nothing here connects, runs a credential command
//! or writes. A Secret's hidden values are dropped before fields are compared, so a result cannot
//! say whether two of them are equal. The status, and the fields that differ on every cluster by
//! nature (`uid`, `resourceVersion`, ...), are left out unless asked for. What each object is going
//! through ([`SideHealth`]) is told whatever is asked for, so a match never hides it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::Deserialize as _;
use serde_json::Value;

use crate::conditions::{ConditionHealth, condition_health};
use crate::read::{KindId, ObjectDetail, with_managed_fields};
use crate::redact;
use crate::replicas::{Health, ReplicaFacts, ReplicaKind, Rollout};
use crate::table::WireItem;

/// `metadata` fields each cluster assigns for itself.
const VOLATILE_METADATA: &[&str] = &[
    "creationTimestamp",
    "deletionTimestamp",
    "generation",
    "managedFields",
    "resourceVersion",
    "selfLink",
    "uid",
];

/// Annotations that record a cluster's own history rather than the object's configuration.
const VOLATILE_ANNOTATIONS: &[&str] = &[
    "deployment.kubernetes.io/revision",
    "kubectl.kubernetes.io/last-applied-configuration",
];

/// What the server's error says for an object that does not exist, after
/// [`crate::cluster::ClusterError::summary`] hid the quoted name.
const HIDDEN_NAME: &str = "\"…\"";

/// Why a side is unavailable when its kind has another scope there, so the read found a different
/// object from the one compared.
pub const OTHER_SCOPE: &str = "this kind has a different scope on this cluster";

/// Ends the path of the row holding a named list's order. No other path can end like this: keys
/// are written `.key` or `["key"]`, and items `[0]` or `[name="..."]`.
const ORDER: &str = "[order]";

/// Which of a cluster's existing read clients a comparison reads through. None of them connects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadThrough {
    /// The cluster's own connection.
    Slot,
    /// The kept-watching feed's connection, else the cluster's own: the side with the problem.
    KeptOrSlot,
    /// The kept-watching feed's connection alone, under its consent: the healthy peer.
    Kept,
}

/// The object compared on each cluster.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompareTarget {
    pub kind: KindId,
    pub namespace: Option<String>,
    pub name: String,
}

/// What one cluster answered.
#[derive(Debug, Clone)]
pub enum SideRead {
    Reading,
    Present(Arc<ObjectDetail>),
    /// The cluster answered that it has no such object.
    Missing,
    /// The cluster could not say, with why, as safe to show.
    Unavailable(String),
}

impl SideRead {
    /// Reads the answer of [`crate::CoreHandle::fetch_object`]. Only the API server's own "not
    /// found" for this kind counts as missing: anything else leaves the object's existence
    /// unknown. An object outside the target's namespace is another object: a cluster where the
    /// kind is cluster-scoped ignores the namespace asked for.
    pub fn from_fetch(target: &CompareTarget, fetched: Result<Arc<ObjectDetail>, String>) -> Self {
        match fetched {
            Ok(detail) if namespace_of(&detail) != target.namespace.as_deref() => {
                Self::Unavailable(OTHER_SCOPE.to_owned())
            }
            Ok(detail) => Self::Present(detail),
            Err(error) if says_not_found(&target.kind, &error) => Self::Missing,
            Err(error) => Self::Unavailable(error),
        }
    }
}

fn namespace_of(detail: &ObjectDetail) -> Option<&str> {
    detail
        .object
        .pointer("/metadata/namespace")
        .and_then(Value::as_str)
        .filter(|namespace| !namespace.is_empty())
}

fn says_not_found(kind: &KindId, error: &str) -> bool {
    error
        .strip_prefix("NotFound: ")
        .and_then(|rest| rest.strip_suffix(" not found"))
        .and_then(|rest| rest.strip_suffix(HIDDEN_NAME))
        .is_some_and(|resource| resource.trim_end() == kind.as_str())
}

/// What a comparison includes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompareOptions {
    /// Keep the metadata each cluster assigns for itself.
    pub include_volatile: bool,
    /// Keep the status. A Secret's is never kept.
    pub include_status: bool,
}

/// What an object is going through on one cluster, whatever fields are compared.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SideHealth {
    pub deleting: bool,
    /// What its status says is wrong, in Flint's own words. `None` is not a claim that it is well.
    pub trouble: Option<String>,
}

/// A cluster's state in a comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideState {
    Reading,
    Present,
    Missing,
    Unavailable(String),
}

/// One field on one cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    Value(Value),
    /// Set, with a value that is never read.
    Hidden,
    /// The object is there without this field.
    NotSet,
    /// The cluster has no such object.
    NoObject,
    /// The cluster has not answered, or could not.
    Unknown,
}

/// How a field compares across the clusters that have the object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Same,
    Differs,
    /// Set on every cluster compared, with values that are hidden and so not compared.
    Hidden,
    /// Fewer than two clusters have the object.
    NotCompared,
}

/// One field across the clusters, `values` in the order of the clusters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareRow {
    pub path: String,
    pub values: Vec<FieldValue>,
    pub state: RowState,
}

/// The comparison's overall answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Reading,
    /// Fewer than two clusters have a readable object.
    NotComparable,
    Differs {
        fields: usize,
    },
    /// The readable objects match, but a cluster lacks the object or could not be read.
    MatchOnSome,
    /// Everything comparable matches; these hidden fields were not compared.
    SameExceptHidden {
        fields: usize,
    },
    Same,
}

/// How much of an incomplete comparison was compared. Counts clusters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    /// Clusters whose objects were compared: none when fewer than two have a readable one.
    pub compared: usize,
    pub total: usize,
    /// Clusters that answered that they have no such object.
    pub missing: usize,
    /// Clusters that could not be read.
    pub unavailable: usize,
}

/// A whole comparison, `sides` in the order of the clusters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    pub sides: Vec<SideState>,
    pub rows: Vec<CompareRow>,
    /// One per cluster, empty where no object was read.
    pub health: Vec<SideHealth>,
    /// What it was asked to include.
    pub options: CompareOptions,
    /// An object has a status, which was not compared.
    pub status_skipped: bool,
    /// The object is a Secret, whose status is never compared, whatever was asked for.
    pub secret: bool,
}

impl CompareRow {
    /// Which clusters hold another value than the most common one, which need not be a majority,
    /// among those that have the object. None when two
    /// values are equally common, so with two clusters neither is called the odd one out, and
    /// none for a list's order. Hidden values count as one, so this says nothing about them.
    pub fn outliers(&self, sides: &[SideState]) -> Vec<bool> {
        let none = vec![false; self.values.len()];
        if self.state != RowState::Differs || self.path.ends_with(ORDER) {
            return none;
        }
        let compared = |side: usize| sides.get(side) == Some(&SideState::Present);
        let votes = |value: &FieldValue| {
            (self.values.iter().enumerate())
                .filter(|(side, other)| compared(*side) && *other == value)
                .count()
        };
        let counted: Vec<(&FieldValue, usize)> = (self.values.iter().enumerate())
            .filter(|(side, _)| compared(*side))
            .map(|(_, value)| (value, votes(value)))
            .collect();
        let most = counted.iter().map(|(_, n)| *n).max().unwrap_or_default();
        let mut leading = counted.iter().filter(|(_, n)| *n == most);
        let Some((common, _)) = leading.next() else {
            return none;
        };
        if leading.any(|(value, _)| value != common) {
            return none;
        }
        (self.values.iter().enumerate())
            .map(|(side, value)| compared(side) && value != *common)
            .collect()
    }
}

impl Comparison {
    /// Forgets what cluster `side` answered, saying why, without comparing again: what it sent
    /// is gone from every row, so none of it can still be drawn or copied.
    pub fn withdraw(&mut self, side: usize, why: &str) {
        let Some(state) = self.sides.get_mut(side) else {
            return;
        };
        *state = SideState::Unavailable(why.to_owned());
        if let Some(health) = self.health.get_mut(side) {
            *health = SideHealth::default();
        }
        for row in &mut self.rows {
            if let Some(value) = row.values.get_mut(side) {
                *value = FieldValue::Unknown;
            }
            row.state = row_state(&row.path, &self.sides, &row.values);
        }
        self.rows.retain(|row| {
            let set = |v: &FieldValue| matches!(v, FieldValue::Value(_) | FieldValue::Hidden);
            row.values.iter().any(set) && is_row(row)
        });
    }

    /// What the verdict leaves out: `None` while a cluster is still being read, and when every
    /// cluster was compared.
    pub fn coverage(&self) -> Option<Coverage> {
        if self.sides.contains(&SideState::Reading) {
            return None;
        }
        let count = |matching: fn(&SideState) -> bool| {
            self.sides.iter().filter(|side| matching(side)).count()
        };
        let present = count(|side| *side == SideState::Present);
        let total = self.sides.len();
        let compared = if present < 2 { 0 } else { present };
        (compared != total).then(|| Coverage {
            compared,
            total,
            missing: count(|side| *side == SideState::Missing),
            unavailable: count(|side| matches!(side, SideState::Unavailable(_))),
        })
    }

    pub fn verdict(&self) -> Verdict {
        if self.sides.contains(&SideState::Reading) {
            return Verdict::Reading;
        }
        let present = self
            .sides
            .iter()
            .filter(|side| **side == SideState::Present)
            .count();
        if present < 2 {
            return Verdict::NotComparable;
        }
        let count = |state| self.rows.iter().filter(|row| row.state == state).count();
        match (count(RowState::Differs), count(RowState::Hidden)) {
            (fields @ 1.., _) => Verdict::Differs { fields },
            _ if present < self.sides.len() => Verdict::MatchOnSome,
            (0, fields @ 1..) => Verdict::SameExceptHidden { fields },
            _ => Verdict::Same,
        }
    }
}

/// Compares `target` as read on each cluster.
pub fn compare(target: &CompareTarget, reads: &[SideRead], options: CompareOptions) -> Comparison {
    let fields: Vec<Option<BTreeMap<String, Field>>> = reads
        .iter()
        .map(|read| match read {
            SideRead::Present(detail) => Some(fields_of(&target.kind, detail, options)),
            _ => None,
        })
        .collect();
    let paths: BTreeSet<&String> = fields.iter().flatten().flat_map(BTreeMap::keys).collect();
    let sides: Vec<SideState> = reads.iter().map(side_state).collect();
    let rows = paths
        .into_iter()
        .map(|path| {
            let values: Vec<FieldValue> = reads
                .iter()
                .zip(&fields)
                .map(|(read, fields)| value_at(read, fields.as_ref(), path))
                .collect();
            let state = row_state(path, &sides, &values);
            CompareRow {
                path: path.clone(),
                values,
                state,
            }
        })
        .filter(is_row)
        .collect();
    let present = || {
        reads.iter().map(|read| match read {
            SideRead::Present(detail) => Some(&detail.object),
            _ => None,
        })
    };
    let secret = redact::is_secret_list(target.kind.as_str())
        || present()
            .flatten()
            .any(|object| is_secret(&target.kind, object));
    Comparison {
        sides,
        rows,
        health: present()
            .map(|object| object.map_or_else(SideHealth::default, |o| health_of(&target.kind, o)))
            .collect(),
        options,
        status_skipped: !secret && !options.include_status && present().flatten().any(has_status),
        secret,
    }
}

fn has_status(object: &Value) -> bool {
    match object.get("status") {
        None | Some(Value::Null) => false,
        Some(Value::Object(fields)) => !fields.is_empty(),
        Some(_) => true,
    }
}

fn is_secret(kind: &KindId, object: &Value) -> bool {
    redact::is_secret_list(kind.as_str()) || redact::is_secret_object(object)
}

fn health_of(kind: &KindId, object: &Value) -> SideHealth {
    let deleting = object.pointer("/metadata/deletionTimestamp");
    SideHealth {
        deleting: deleting.is_some_and(|at| !at.is_null()),
        trouble: (!is_secret(kind, object))
            .then(|| replicas_trouble(kind, object).or_else(|| status_trouble(kind, object)))
            .flatten(),
    }
}

/// A workload short of its replicas, by the rule its list's Ready column follows.
fn replicas_trouble(kind: &KindId, object: &Value) -> Option<String> {
    let name = object.get("kind").and_then(Value::as_str)?;
    let kind = ReplicaKind::detect(Some(kind.group()), name)?;
    let item = WireItem::deserialize(object).ok()?;
    let facts = ReplicaFacts::from_object(kind, &item, item.metadata.generation);
    if !matches!(facts.health(), Health::Red | Health::Amber) {
        return None;
    }
    if facts.rollout() == Rollout::Stuck {
        return Some("rollout stuck".to_owned());
    }
    Some(format!("{} of {} ready", facts.ready, facts.desired))
}

/// Kinds whose conditions Flint knows one by one ([`condition_health`]).
const KNOWN_CONDITIONS: &[&str] = &[
    "pods",
    "nodes",
    "deployments.apps",
    "jobs.batch",
    "horizontalpodautoscalers.autoscaling",
    "customresourcedefinitions.apiextensions.k8s.io",
];
/// Conditions whose `False` means trouble whatever the kind. Any other can be an idle state of a
/// healthy object: an operator's `Progressing` is `False` once it has nothing to do.
const TROUBLE_WHEN_FALSE: &[&str] = &["Ready", "Available", "Healthy"];
/// Kinds whose phase says that they are not there yet, or failed.
const KNOWN_PHASES: &[&str] = &["pods", "persistentvolumes", "persistentvolumeclaims"];

/// Whether a condition says that something is wrong with an object of `kind`; in doubt, no.
fn is_failing(kind: &KindId, type_: &str, status: &str, reason: Option<&str>) -> bool {
    let kind = kind.as_str();
    if TROUBLE_WHEN_FALSE.contains(&type_) && status == "False" {
        return true;
    }
    // One that stopped reporting is `Unknown`, which is not ready either.
    if type_ == "Ready" && status == "Unknown" && ["pods", "nodes"].contains(&kind) {
        return true;
    }
    KNOWN_CONDITIONS.contains(&kind)
        && condition_health(type_, status, reason) == ConditionHealth::Failing
}

/// The first condition known to be failing, `Ready` before the others, or a phase that is not
/// there yet. Only words from Flint's own lists are repeated, never the server's text.
fn status_trouble(kind: &KindId, object: &Value) -> Option<String> {
    let status = object.get("status")?;
    let phase = status.get("phase").and_then(Value::as_str);
    if phase == Some("Succeeded") {
        // A finished pod is not ready, and nothing is wrong with it.
        return None;
    }
    let conditions = status.get("conditions").and_then(Value::as_array);
    let mut failing: Vec<(&str, &str)> = (conditions.into_iter().flatten())
        .filter_map(|condition| {
            let text = |field: &str| condition.get(field).and_then(Value::as_str);
            let (type_, status) = (text("type")?, text("status")?);
            is_failing(kind, type_, status, text("reason")).then_some((type_, status))
        })
        .collect();
    failing.sort_by_key(|(type_, _)| *type_ != "Ready");
    if let Some((type_, status)) = failing.first() {
        return Some(format!("{type_} is {status}"));
    }
    phase
        .filter(|_| KNOWN_PHASES.contains(&kind.as_str()))
        .filter(|phase| ["Pending", "Failed", "Lost"].contains(phase))
        .map(|phase| format!("phase is {phase}"))
}

/// An order row only exists to report a reorder.
fn is_row(row: &CompareRow) -> bool {
    !row.path.ends_with(ORDER) || row.state == RowState::Differs
}

fn side_state(read: &SideRead) -> SideState {
    match read {
        SideRead::Reading => SideState::Reading,
        SideRead::Present(_) => SideState::Present,
        SideRead::Missing => SideState::Missing,
        SideRead::Unavailable(why) => SideState::Unavailable(why.clone()),
    }
}

fn value_at(read: &SideRead, fields: Option<&BTreeMap<String, Field>>, path: &str) -> FieldValue {
    match (read, fields) {
        (SideRead::Missing, _) => FieldValue::NoObject,
        (_, Some(fields)) => match fields.get(path) {
            Some(Field::Value(value)) => FieldValue::Value(value.clone()),
            Some(Field::Hidden) => FieldValue::Hidden,
            None => FieldValue::NotSet,
        },
        _ => FieldValue::Unknown,
    }
}

fn row_state(path: &str, sides: &[SideState], values: &[FieldValue]) -> RowState {
    let compared: Vec<&FieldValue> = sides
        .iter()
        .zip(values)
        .filter(|(side, _)| **side == SideState::Present)
        .map(|(_, value)| value)
        .collect();
    let Some(first) = compared.first() else {
        return RowState::NotCompared;
    };
    if compared.len() < 2 {
        return RowState::NotCompared;
    }
    if path.ends_with(ORDER) {
        return order_state(&compared);
    }
    let not_set = |value: &&FieldValue| **value == FieldValue::NotSet;
    if compared.iter().any(not_set) {
        // Which keys exist is shown either way, so a key on one side only is a real difference.
        return RowState::Differs;
    }
    if compared.iter().any(|value| **value == FieldValue::Hidden) {
        return RowState::Hidden;
    }
    if compared.iter().all(|value| value == first) {
        RowState::Same
    } else {
        RowState::Differs
    }
}

/// Whether the names two clusters share come in a different order. An added or removed item is
/// already a row of its own, so it does not count as a reorder.
fn order_state(compared: &[&FieldValue]) -> RowState {
    let lists: Vec<&[Value]> = compared
        .iter()
        .filter_map(|value| match value {
            FieldValue::Value(Value::Array(names)) => Some(names.as_slice()),
            _ => None,
        })
        .collect();
    let reordered = lists.iter().enumerate().any(|(ix, first)| {
        lists[ix + 1..]
            .iter()
            .any(|second| shared(first, second) != shared(second, first))
    });
    if reordered {
        RowState::Differs
    } else {
        RowState::Same
    }
}

/// The names of `list` that `other` also has, in `list`'s order.
fn shared<'a>(list: &'a [Value], other: &[Value]) -> Vec<&'a str> {
    let other: BTreeSet<&str> = other.iter().filter_map(Value::as_str).collect();
    list.iter()
        .filter_map(Value::as_str)
        .filter(|name| other.contains(name))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Field {
    Value(Value),
    Hidden,
}

/// The object's fields by path, with hidden values already gone.
fn fields_of(
    kind: &KindId,
    detail: &ObjectDetail,
    options: CompareOptions,
) -> BTreeMap<String, Field> {
    let is_secret = is_secret(kind, &detail.object);
    let mut object = if options.include_volatile && !is_secret {
        with_managed_fields(&detail.object, detail.managed_fields.as_ref())
    } else {
        detail.object.clone()
    };
    if !options.include_volatile {
        strip_volatile(&mut object);
    }
    if (!options.include_status || is_secret)
        && let Some(root) = object.as_object_mut()
    {
        root.remove("status");
    }
    let mut out = BTreeMap::new();
    if is_secret {
        take_secret_values(&mut object, &mut out);
    }
    walk("", &object, &mut out);
    out
}

fn strip_volatile(object: &mut Value) {
    let Some(root) = object.as_object_mut() else {
        return;
    };
    let Some(meta) = root.get_mut("metadata").and_then(Value::as_object_mut) else {
        return;
    };
    for field in VOLATILE_METADATA {
        meta.remove(*field);
    }
    if let Some(annotations) = meta.get_mut("annotations").and_then(Value::as_object_mut) {
        for key in VOLATILE_ANNOTATIONS {
            annotations.remove(*key);
        }
        if annotations.is_empty() {
            meta.remove("annotations");
        }
    }
    if let Some(owners) = meta
        .get_mut("ownerReferences")
        .and_then(Value::as_array_mut)
    {
        for owner in owners.iter_mut().filter_map(Value::as_object_mut) {
            owner.remove("uid");
        }
    }
}

/// Moves what a Secret hides out of `object`, recording only that each key is set. Every
/// annotation is hidden, so neither what is drawn nor the verdict depends on one's value. A value
/// of an unexpected shape is hidden whole.
fn take_secret_values(object: &mut Value, out: &mut BTreeMap<String, Field>) {
    let Some(root) = object.as_object_mut() else {
        return;
    };
    for field in ["data", "stringData"] {
        if let Some(values) = root.remove(field) {
            hide(field, &values, out);
        }
    }
    let annotations = root
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .and_then(|meta| meta.remove("annotations"));
    if let Some(annotations) = annotations {
        hide("metadata.annotations", &annotations, out);
    }
}

/// Records each key of `values` at `path` as hidden.
fn hide(path: &str, values: &Value, out: &mut BTreeMap<String, Field>) {
    match values {
        Value::Object(map) if !map.is_empty() => {
            for key in map.keys() {
                out.insert(child_path(path, key), Field::Hidden);
            }
        }
        Value::Object(_) => {}
        _ => {
            out.insert(path.to_owned(), Field::Hidden);
        }
    }
}

fn walk(path: &str, value: &Value, out: &mut BTreeMap<String, Field>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                walk(&child_path(path, key), child, out);
            }
        }
        Value::Array(items) if !items.is_empty() => match item_names(items) {
            Some(names) => {
                let order = names.iter().map(|name| Value::from(*name)).collect();
                out.insert(format!("{path}{ORDER}"), Field::Value(Value::Array(order)));
                for (name, item) in names.into_iter().zip(items) {
                    let quoted = Value::from(name).to_string();
                    walk(&format!("{path}[name={quoted}]"), item, out);
                }
            }
            None => {
                for (index, item) in items.iter().enumerate() {
                    walk(&format!("{path}[{index}]"), item, out);
                }
            }
        },
        leaf => {
            out.insert(path.to_owned(), Field::Value(leaf.clone()));
        }
    }
}

/// Each item's `name`, when all have a different one: containers, ports and env vars then match
/// by name, so one inserted item doesn't shift the rest. Their order can matter (init containers
/// run in it, env vars refer to earlier ones), so it is compared as a row of its own.
fn item_names(items: &[Value]) -> Option<Vec<&str>> {
    let names: Vec<&str> = items
        .iter()
        .map(|item| item.get("name").and_then(Value::as_str))
        .collect::<Option<_>>()?;
    let unique: BTreeSet<&&str> = names.iter().collect();
    (unique.len() == names.len()).then_some(names)
}

/// `path.key`, or `path["key"]` for a key that is not a plain word, so that a key holding dots
/// (`app.kubernetes.io/name`) cannot read as a nested path.
fn child_path(path: &str, key: &str) -> String {
    let plain = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    match (plain, path.is_empty()) {
        (true, true) => key.to_owned(),
        (true, false) => format!("{path}.{key}"),
        (false, _) => format!("{path}[{}]", Value::from(key)),
    }
}

#[cfg(test)]
#[path = "compare_tests.rs"]
mod tests;
