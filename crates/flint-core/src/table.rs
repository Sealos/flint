//! The server-side Table format (`as=Table;g=meta.k8s.io`), the rows built from it, and one-shot
//! Table lists.
//!
//! Tables carry each row's identity with `includeObject=Metadata`. Live lists and watches for
//! Deployments, StatefulSets and DaemonSets ask for `Object` to read replica counts and rollout
//! state. See `docs/spikes/table-watch.md` for the wire format. Rows also keep labels, the GitOps
//! manager named by annotations, and the controller owner's kind and uid. The detail view fetches
//! the full object. The UI computes `Age` from `creationTimestamp`, and repeated strings are
//! interned per kind.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use kube::Client;
use kube::api::{DynamicObject, ListParams, Request};
use kube::core::Resource;
use serde::Deserialize;
use serde_json::Value;

use crate::api_error::{ApiError, ApiErrorKind};
use crate::api_path::{self, PathError};
use crate::autoscaler_hold::{self, RowHold};
use crate::cluster::{self, ClusterError};
use crate::gitops;
use crate::karpenter_protect;
use crate::paging;
use crate::read::{KindInfo, ListQuery};
use crate::replicas::{ReplicaFacts, ReplicaKind};

/// Asks for a Table and accepts plain JSON from servers that cannot produce one.
pub(crate) const TABLE_ACCEPT: &str =
    "application/json;as=Table;v=v1;g=meta.k8s.io, application/json";

// ---------------------------------------------------------------------------------------------
// Public row model

/// How a column's cells are typed, from the Table's `columnDefinitions[].type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColumnType {
    String,
    Integer,
    Number,
    Boolean,
    Date,
    Other,
}

impl ColumnType {
    fn parse(s: &str) -> Self {
        match s {
            "string" => ColumnType::String,
            "integer" => ColumnType::Integer,
            "number" => ColumnType::Number,
            "boolean" => ColumnType::Boolean,
            "date" => ColumnType::Date,
            _ => ColumnType::Other,
        }
    }
}

/// What a column shows, so front ends can treat the special ones specially.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColumnRole {
    /// The object name (always the first server column).
    Name,
    /// Added by Flint for namespaced kinds, right after Name. Servers omit it from Tables.
    Namespace,
    /// Computed from `creationTimestamp`; never stored as the server's frozen text.
    Age,
    /// Readiness and rollout state computed by Flint for live workload lists.
    Ready,
    Value,
    /// CPU in use, added by a list view from the metrics poll. Rows hold no cell for it.
    CpuUsage,
    /// Memory in use, added by a list view from the metrics poll. Rows hold no cell for it.
    MemoryUsage,
    NamespaceProblems,
    NamespacePods,
    NamespaceCpu,
    NamespaceMemory,
    /// The Karpenter NodePool a node came from, from its `karpenter.sh/nodepool` label. Added by
    /// Flint to node lists; a list draws it only while some row has one.
    NodePool,
}

impl ColumnRole {
    pub fn is_namespace_aggregate(self) -> bool {
        matches!(
            self,
            Self::NamespaceProblems
                | Self::NamespacePods
                | Self::NamespaceCpu
                | Self::NamespaceMemory
        )
    }
}

/// One column. A kind's columns are shared (`Arc<[Column]>`) by every snapshot until the
/// server's definitions change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Column {
    pub name: Box<str>,
    pub ty: ColumnType,
    /// The server's `format` hint (`name`, `quantity`, `date`, …), possibly empty.
    pub format: Box<str>,
    pub description: Box<str>,
    /// 0 for the default `kubectl get` columns, 1 and up for `-o wide` extras.
    pub priority: i32,
    pub role: ColumnRole,
}

impl Column {
    pub(crate) fn is_status(&self) -> bool {
        self.role == ColumnRole::Value && self.name.eq_ignore_ascii_case("Status")
    }

    /// The column's identity, apart from its header text: what a remembered sort is saved by.
    /// The columns Flint draws from the object's metadata are `flint:name`, `flint:namespace`
    /// and `flint:age`; Ready is `flint:ready`. The server's other columns are `server:<header>`.
    /// A column Flint computes itself gets a role and a `flint:` key of its own, separate from a server
    /// column with the same header. Keys are saved in `state.toml`: a shipped key never changes.
    pub fn key(&self) -> String {
        match self.role {
            ColumnRole::Name => "flint:name".to_owned(),
            ColumnRole::Namespace => "flint:namespace".to_owned(),
            ColumnRole::Age => "flint:age".to_owned(),
            ColumnRole::Ready => "flint:ready".to_owned(),
            ColumnRole::Value => format!("server:{}", self.name),
            ColumnRole::CpuUsage => "flint:cpu-usage".to_owned(),
            ColumnRole::MemoryUsage => "flint:memory-usage".to_owned(),
            ColumnRole::NamespaceProblems => "flint:namespace-problems".to_owned(),
            ColumnRole::NamespacePods => "flint:namespace-pods".to_owned(),
            ColumnRole::NamespaceCpu => "flint:namespace-cpu".to_owned(),
            ColumnRole::NamespaceMemory => "flint:namespace-memory".to_owned(),
            ColumnRole::NodePool => "flint:node-pool".to_owned(),
        }
    }

    /// A column Flint fills in itself, with no server definition behind it.
    pub fn synthetic(name: &str, ty: ColumnType, role: ColumnRole) -> Self {
        Column {
            name: name.into(),
            ty,
            format: "".into(),
            description: "".into(),
            priority: 0,
            role,
        }
    }
}

/// Live usage columns shared by single-cluster and combined views.
pub fn usage_columns() -> [Column; 2] {
    [
        Column::synthetic("CPU", ColumnType::Number, ColumnRole::CpuUsage),
        Column::synthetic("Memory", ColumnType::Number, ColumnRole::MemoryUsage),
    ]
}

/// The aggregate columns in the Namespaces list. The view supplies their live values.
pub fn namespace_columns() -> [Column; 4] {
    [
        Column {
            description: "failing pods and stalled workloads".into(),
            ..Column::synthetic(
                "Problems",
                ColumnType::Integer,
                ColumnRole::NamespaceProblems,
            )
        },
        Column::synthetic("Pods", ColumnType::Integer, ColumnRole::NamespacePods),
        Column::synthetic("CPU", ColumnType::Number, ColumnRole::NamespaceCpu),
        Column::synthetic("Memory", ColumnType::Number, ColumnRole::NamespaceMemory),
    ]
}

/// One cell, kept compact (24 bytes). Name, Namespace and Age refer to the row's own fields
/// instead of copying them.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    /// [`Row::name`].
    Name,
    /// [`Row::namespace`].
    Namespace,
    /// Age from [`Row::created`].
    Age,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// Text, interned per kind.
    Text(Arc<str>),
    /// A point in time (Unix seconds). Date columns arrive as relative text ("5m") frozen when
    /// the server sent them; Flint turns that into an approximate timestamp so ages keep counting.
    Time(i64),
    /// Readiness and rollout facts for a workload. Boxed to keep other cells compact.
    Replicas(Box<ReplicaFacts>),
}

/// The controller owner reference's interned identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerOwner {
    pub group: Arc<str>,
    pub kind: Arc<str>,
    pub uid: Arc<str>,
}

/// One object in a list.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// The object's uid; `namespace/name` for APIs that send none (metrics.k8s.io).
    pub uid: Box<str>,
    pub name: Box<str>,
    pub namespace: Option<Arc<str>>,
    pub resource_version: Box<str>,
    /// `metadata.generation`: changes with the spec only, unlike the resource version.
    pub generation: Option<i64>,
    /// `metadata.creationTimestamp`, Unix seconds.
    pub created: Option<i64>,
    pub labels: Box<[(Arc<str>, Arc<str>)]>,
    pub controller_owner: Option<ControllerOwner>,
    /// One per column of the snapshot.
    pub cells: Box<[Cell]>,
}

impl Row {
    /// The cell's display text in a list. `now` is Unix seconds.
    pub fn cell_text(&self, index: usize, now: i64) -> Cow<'_, str> {
        match self.cells.get(index) {
            None | Some(Cell::Null) => Cow::Borrowed(""),
            Some(Cell::Name) => Cow::Borrowed(&self.name),
            Some(Cell::Namespace) => Cow::Borrowed(self.namespace.as_deref().unwrap_or("")),
            Some(Cell::Age) => match self.created {
                Some(t) => Cow::Owned(list_age(now - t)),
                None => Cow::Borrowed("<unknown>"),
            },
            Some(Cell::Bool(b)) => Cow::Borrowed(if *b { "true" } else { "false" }),
            Some(Cell::Int(i)) => Cow::Owned(i.to_string()),
            Some(Cell::Float(f)) => Cow::Owned(f.to_string()),
            Some(Cell::Text(s)) => Cow::Borrowed(s),
            Some(Cell::Time(t)) => Cow::Owned(list_age(now - t)),
            Some(Cell::Replicas(facts)) => Cow::Owned(facts.text()),
        }
    }

    /// Seconds since the object was created.
    pub fn age(&self, now: i64) -> Option<i64> {
        self.created.map(|c| now - c)
    }

    /// The label's value, if set.
    pub fn label(&self, key: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(k, _)| &**k == key)
            .map(|(_, v)| &**v)
    }

    /// Whether Karpenter manages this node and its `karpenter.sh/do-not-disrupt` annotation
    /// protects it ([`karpenter_protect::Protection::Protected`]). Read from the list's own
    /// metadata; always false for a row that is not a node.
    pub fn protected_from_disruption(&self) -> bool {
        self.label(karpenter_protect::ROW_PROTECTED_KEY).is_some()
    }

    /// The pause or hold of this ScaledObject or HorizontalPodAutoscaler, read from the list's
    /// own metadata; none for a row of another kind.
    pub fn hold(&self) -> Option<RowHold> {
        RowHold::from_row(self.label(autoscaler_hold::ROW_HELD_KEY)?)
    }

    /// The Argo CD or Flux object managing this one, else the plain Helm release that installed
    /// it, as [`gitops::ManagedBy`] prints it. Read from the list's own metadata. A Secret list
    /// must not show or match it: its annotations are
    /// masked.
    pub fn managed_by(&self) -> Option<&str> {
        self.label(gitops::ROW_MANAGER_KEY)
    }
}

/// Whether a kind's rows came from a server Table or from the name/namespace/age fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListFormat {
    #[default]
    Table,
    /// The server did not return a Table: columns are Name, Namespace and Age only.
    Fallback,
}

/// Compact list ages. The second unit is omitted when zero, and months are 30 days.
fn list_age(seconds: i64) -> String {
    if seconds < 0 {
        return "<invalid>".into();
    }
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    let days = hours / 24;
    let (major, unit, minor, suffix) = if hours < 24 {
        (hours, 'h', minutes % 60, 'm')
    } else if days < 365 {
        (days, 'd', hours % 24, 'h')
    } else {
        (days / 365, 'y', (days % 365 / 30).min(11), 'm')
    };
    if minor == 0 {
        format!("{major}{unit}")
    } else {
        format!("{major}{unit}{minor}{suffix}")
    }
}

/// Formats a duration like `kubectl get` does (`45s`, `5m30s`, `3h`, `2d5h`, `3y45d`).
pub fn human_duration(seconds: i64) -> String {
    if seconds < -1 {
        return "<invalid>".into();
    }
    let s = seconds.max(0);
    if s < 120 {
        return format!("{s}s");
    }
    let m = s / 60;
    if m < 10 {
        return if s % 60 == 0 {
            format!("{m}m")
        } else {
            format!("{m}m{}s", s % 60)
        };
    }
    if m < 180 {
        return format!("{m}m");
    }
    let h = m / 60;
    if h < 8 {
        return if m % 60 == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{}m", m % 60)
        };
    }
    if h < 48 {
        return format!("{h}h");
    }
    let d = h / 24;
    if h < 24 * 8 {
        return if h % 24 == 0 {
            format!("{d}d")
        } else {
            format!("{d}d{}h", h % 24)
        };
    }
    if h < 24 * 365 * 2 {
        return format!("{d}d");
    }
    let y = d / 365;
    if h < 24 * 365 * 8 {
        return if d % 365 == 0 {
            format!("{y}y")
        } else {
            format!("{y}y{}d", d % 365)
        };
    }
    format!("{y}y")
}

/// Parses a duration printed by [`human_duration`] (or the server's equivalent) into seconds.
pub(crate) fn parse_human_duration(text: &str) -> Option<i64> {
    let mut total: i64 = 0;
    let mut number: Option<i64> = None;
    let mut any = false;
    for c in text.trim().chars() {
        if let Some(d) = c.to_digit(10) {
            number = Some(
                number
                    .unwrap_or(0)
                    .checked_mul(10)?
                    .checked_add(i64::from(d))?,
            );
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'y' => 365 * 86_400,
            _ => return None,
        };
        total = total.checked_add(number.take()?.checked_mul(unit)?)?;
        any = true;
    }
    (any && number.is_none()).then_some(total)
}

/// Unix seconds of an RFC 3339 timestamp.
pub(crate) fn parse_timestamp(text: &str) -> Option<i64> {
    text.parse::<k8s_openapi::jiff::Timestamp>()
        .ok()
        .map(|t| t.as_second())
}

/// Unix seconds as an RFC 3339 timestamp (`2026-01-01T00:00:00Z`).
pub fn format_timestamp(seconds: i64) -> Option<String> {
    k8s_openapi::jiff::Timestamp::from_second(seconds)
        .ok()
        .map(|t| t.to_string())
}

/// The current time in Unix seconds.
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

// ---------------------------------------------------------------------------------------------
// Wire format

/// Any object a list or watch returns: a Table, a plain `*List` (fallback), a single plain object
/// (fallback watch event), or a `Status`. Unknown fields, `managedFields` included, are skipped
/// by the parser and never stored.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireObject {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub metadata: WireMeta,
    #[serde(default)]
    pub column_definitions: Option<Vec<WireColumn>>,
    #[serde(default)]
    pub rows: Option<Vec<WireRow>>,
    #[serde(default, deserialize_with = "fallback_items")]
    pub items: Option<Vec<WireItem>>,
    /// `Status` fields.
    #[serde(default)]
    pub code: Option<u16>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

impl WireObject {
    pub fn is_table(&self) -> bool {
        self.kind == "Table"
    }

    pub fn is_status(&self) -> bool {
        self.kind == "Status"
    }

    /// Whether this is the bookmark that ends a streaming list's initial events. The annotation
    /// sits on the Table's fake row object, or on the object itself for plain JSON.
    pub fn is_initial_events_end(&self) -> bool {
        let marked = |m: &WireMeta| {
            m.annotations
                .as_ref()
                .is_some_and(|a| a.initial_events_end.as_deref() == Some("true"))
        };
        marked(&self.metadata)
            || self
                .rows
                .iter()
                .flatten()
                .any(|r| r.object.as_ref().is_some_and(|o| marked(&o.metadata)))
    }

    /// A `Status` as a message, for errors.
    pub fn status_message(&self) -> String {
        let reason = self.reason.as_deref().unwrap_or("");
        let message = self.message.as_deref().unwrap_or("");
        match (reason.is_empty(), message.is_empty()) {
            (false, false) => format!("{reason}: {message}"),
            (false, true) => reason.to_owned(),
            (true, false) => message.to_owned(),
            (true, true) => format!("HTTP {}", self.code.unwrap_or(0)),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireMeta {
    #[serde(default)]
    pub resource_version: Option<String>,
    #[serde(default, rename = "continue")]
    pub continue_: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub uid: Option<String>,
    #[serde(default)]
    pub creation_timestamp: Option<String>,
    #[serde(default)]
    pub generation: Option<i64>,
    #[serde(default)]
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    owner_references: Option<Vec<WireOwnerReference>>,
    /// Only the annotations Flint needs are parsed; the rest are skipped.
    #[serde(default)]
    pub annotations: Option<MarkerAnnotations>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireOwnerReference {
    #[serde(default)]
    api_version: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    uid: String,
    controller: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct MarkerAnnotations {
    #[serde(default, rename = "k8s.io/initial-events-end")]
    pub initial_events_end: Option<String>,
    #[serde(
        default,
        rename = "argocd.argoproj.io/tracking-id",
        deserialize_with = "text_or_none"
    )]
    argo_tracking_id: Option<String>,
    #[serde(
        default,
        rename = "argocd.argoproj.io/instance",
        deserialize_with = "text_or_none"
    )]
    argo_instance: Option<String>,
    #[serde(
        default,
        rename = "kustomize.toolkit.fluxcd.io/name",
        deserialize_with = "text_or_none"
    )]
    flux_kustomize_name: Option<String>,
    #[serde(
        default,
        rename = "kustomize.toolkit.fluxcd.io/namespace",
        deserialize_with = "text_or_none"
    )]
    flux_kustomize_namespace: Option<String>,
    #[serde(
        default,
        rename = "helm.toolkit.fluxcd.io/name",
        deserialize_with = "text_or_none"
    )]
    flux_helm_name: Option<String>,
    #[serde(
        default,
        rename = "helm.toolkit.fluxcd.io/namespace",
        deserialize_with = "text_or_none"
    )]
    flux_helm_namespace: Option<String>,
    #[serde(
        default,
        rename = "karpenter.sh/do-not-disrupt",
        deserialize_with = "text_or_none"
    )]
    karpenter_do_not_disrupt: Option<String>,
    #[serde(
        default,
        rename = "autoscaling.keda.sh/paused",
        deserialize_with = "text_or_none"
    )]
    keda_paused: Option<String>,
    #[serde(
        default,
        rename = "autoscaling.keda.sh/paused-replicas",
        deserialize_with = "text_or_none"
    )]
    keda_paused_replicas: Option<String>,
    #[serde(
        default,
        rename = "flint.dev/held-replicas",
        deserialize_with = "text_or_none"
    )]
    hpa_held: Option<String>,
    #[serde(
        default,
        rename = "meta.helm.sh/release-name",
        deserialize_with = "text_or_none"
    )]
    helm_release_name: Option<String>,
    #[serde(
        default,
        rename = "meta.helm.sh/release-namespace",
        deserialize_with = "text_or_none"
    )]
    helm_release_namespace: Option<String>,
}

impl MarkerAnnotations {
    /// The GitOps marker at `key`, for [`gitops::managed_by`].
    fn gitops_marker(&self, key: &str) -> Option<&str> {
        match key {
            "argocd.argoproj.io/tracking-id" => &self.argo_tracking_id,
            "argocd.argoproj.io/instance" => &self.argo_instance,
            "kustomize.toolkit.fluxcd.io/name" => &self.flux_kustomize_name,
            "kustomize.toolkit.fluxcd.io/namespace" => &self.flux_kustomize_namespace,
            "helm.toolkit.fluxcd.io/name" => &self.flux_helm_name,
            "helm.toolkit.fluxcd.io/namespace" => &self.flux_helm_namespace,
            "meta.helm.sh/release-name" => &self.helm_release_name,
            "meta.helm.sh/release-namespace" => &self.helm_release_namespace,
            _ => return None,
        }
        .as_deref()
    }
}

impl MarkerAnnotations {
    /// The pause or hold annotation at `key`, for [`RowHold::of`].
    fn hold_marker(&self, key: &str) -> Option<&str> {
        match key {
            autoscaler_hold::KEDA_PAUSED => &self.keda_paused,
            autoscaler_hold::KEDA_PAUSED_REPLICAS => &self.keda_paused_replicas,
            autoscaler_hold::HPA_HELD => &self.hpa_held,
            _ => return None,
        }
        .as_deref()
    }
}

/// A marker that is not text counts as absent, so one odd annotation cannot fail a whole list.
fn text_or_none<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => Some(text),
        _ => None,
    })
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WireColumn {
    pub name: String,
    #[serde(rename = "type", default)]
    pub ty: String,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireRow {
    #[serde(default)]
    pub cells: Vec<Value>,
    #[serde(default)]
    pub object: Option<WireItem>,
}

/// A row's object or a fallback list item. Full workload objects also carry replica fields.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct WireItem {
    #[serde(default)]
    pub metadata: WireMeta,
    // Keep metadata-only rows small, even for large lists of Pods.
    pub spec: Option<Box<WireWorkloadSpec>>,
    pub status: Option<Box<WireWorkloadStatus>>,
}

/// A plain list has no replica column. Its items can have arbitrary spec and status schemas.
fn fallback_items<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<WireItem>>, D::Error> {
    #[derive(Deserialize)]
    struct MetadataItem {
        #[serde(default)]
        metadata: WireMeta,
    }

    Ok(Option::<Vec<MetadataItem>>::deserialize(d)?.map(|items| {
        items
            .into_iter()
            .map(|item| WireItem {
                metadata: item.metadata,
                ..WireItem::default()
            })
            .collect()
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct WireWorkloadSpec {
    pub replicas: Option<i64>,
    pub paused: bool,
    pub update_strategy: WireStrategy,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct WireStrategy {
    #[serde(rename = "type")]
    pub ty: String,
    pub rolling_update: WireRollingUpdate,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WireRollingUpdate {
    pub partition: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct WireWorkloadStatus {
    pub replicas: i64,
    pub ready_replicas: i64,
    pub updated_replicas: i64,
    pub available_replicas: i64,
    pub observed_generation: i64,
    pub number_ready: i64,
    pub desired_number_scheduled: i64,
    pub current_number_scheduled: i64,
    pub updated_number_scheduled: i64,
    pub number_available: i64,
    pub conditions: Vec<WireCondition>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WireCondition {
    #[serde(rename = "type")]
    pub ty: String,
    pub reason: String,
    pub message: String,
}

/// One line of a watch stream.
#[derive(Debug, Deserialize)]
pub(crate) struct WireEvent {
    #[serde(rename = "type")]
    pub ty: EventType,
    #[serde(default)]
    pub object: WireObject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum EventType {
    Added,
    Modified,
    Deleted,
    Bookmark,
    Error,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------------------------
// Building rows

/// The fewest new strings between two prunes that [`Interner::intern`] triggers.
const PRUNE_MIN: usize = 4096;

/// Interns repeated strings (statuses, node names, label keys, namespaces) for one kind.
///
/// Strings no row uses are dropped once as many new strings came in since the last prune as
/// that prune kept (and at least [`PRUNE_MIN`]), so a watch that runs for days through steady
/// churn (rollouts, CronJobs, autoscaling: every new pod brings a unique name, IP and labels)
/// holds fewer than `2 × kept + PRUNE_MIN` strings, where `kept` is what was still held at the
/// last prune: by rows, or by the snapshot published last. The bound follows the live count at
/// that prune, so after a big drop it shrinks only with the next one. Pruning walks the set
/// once per `max(PRUNE_MIN, kept)` inserts: amortised O(1) per insert.
///
/// A relist marks every string its rows ask for ([`Interner::begin_relist`]); when it completes,
/// [`Interner::keep_relisted`] drops the rest in one walk over the distinct strings, without
/// hashing what the rows hold again.
#[derive(Debug, Default)]
pub(crate) struct Interner {
    /// Each string, with the relist that last asked for it.
    set: HashMap<Arc<str>, u64>,
    /// The relist in progress, or the last one.
    relist: u64,
    /// New strings since the last prune.
    inserts: usize,
    /// How many strings the last prune kept.
    kept: usize,
    /// The most strings held as a relist began or ended, since the table was last given back.
    /// Read before the relist's rows arrive, so outgoing and incoming strings aren't added up.
    /// A failed poll's strings are pruned when it is abandoned, so they don't count.
    high: usize,
    /// How many strings in the set the relist in progress has marked.
    incoming: usize,
    /// The most strings it had marked at once, before a prune dropped some of them. A string
    /// pruned and asked for again is then not counted twice.
    incoming_peak: usize,
    /// The highest capacity seen since shrinking, before retains can hide buckets as tombstones.
    peak_capacity: usize,
    #[cfg(test)]
    prunes: usize,
    #[cfg(test)]
    shrinks: usize,
}

impl Interner {
    pub fn intern(&mut self, s: &str) -> Arc<str> {
        if let Some((existing, &last)) = self.set.get_key_value(s) {
            let existing = existing.clone();
            // Marked once per relist: a second lookup only for a string's first use in it.
            if last != self.relist
                && let Some(last) = self.set.get_mut(s)
            {
                *last = self.relist;
                self.incoming += 1;
            }
            return existing;
        }
        let fresh: Arc<str> = s.into();
        self.set.insert(fresh.clone(), self.relist);
        self.incoming += 1;
        self.inserts += 1;
        if self.inserts >= PRUNE_MIN.max(self.kept) {
            self.prune();
        }
        fresh
    }

    /// Drops strings no row uses any more. A string the last published snapshot still holds
    /// survives until a later prune.
    pub fn prune(&mut self) {
        self.peak_capacity = self.peak_capacity.max(self.set.capacity());
        self.incoming_peak = self.incoming_peak.max(self.incoming);
        let relist = self.relist;
        let mut marked = 0;
        self.set.retain(|s, last| {
            let used = Arc::strong_count(s) > 1;
            marked += usize::from(used && *last == relist);
            used
        });
        self.incoming = marked;
        self.kept = self.set.len();
        self.inserts = 0;
        // After a big drop, give the table back too, so later prunes walk what is left.
        if self.set.capacity() > 4 * self.kept.max(PRUNE_MIN) {
            self.shrink_to_fit();
        }
        #[cfg(test)]
        {
            self.prunes += 1;
        }
    }

    /// Starts marking the strings a relist's rows ask for.
    pub fn begin_relist(&mut self) {
        self.high = self.high.max(self.set.len());
        self.incoming = 0;
        self.incoming_peak = 0;
        self.relist += 1;
    }

    /// Marks again, for a new relist, exactly the strings in `used`: the relist's rows, when
    /// some rows it asked for were replaced or removed before it completed, so their strings
    /// are not kept for rows that are gone.
    pub fn remark<'a>(&mut self, used: impl Iterator<Item = &'a Arc<str>>) {
        // What the relist asked for before its rows were discarded counts as a list it held.
        self.high = self.high.max(self.incoming_peak).max(self.incoming);
        self.incoming = 0;
        self.incoming_peak = 0;
        self.relist += 1;
        for s in used {
            if let Some(last) = self.set.get_mut(&**s)
                && *last != self.relist
            {
                *last = self.relist;
                self.incoming += 1;
            }
        }
    }

    /// Keeps only the strings the relist asked for, so strings only older snapshots hold leave
    /// the set at once and are freed with them.
    pub fn keep_relisted(&mut self) {
        let relist = self.relist;
        self.peak_capacity = self.peak_capacity.max(self.set.capacity());
        self.set.retain(|_, last| *last == relist);
        self.kept = self.set.len();
        // Give the table back once the list has dropped to half or less, in one relist or over
        // several. Steady polling never gets there, even when it replaces every string, so it
        // does not shrink and regrow the table.
        self.high = self.high.max(self.kept);
        let halved = self.kept * 2 <= self.high;
        if halved && self.peak_capacity > 4 * self.kept.max(16) {
            self.shrink_to_fit();
            self.high = self.kept;
        }
        self.inserts = 0;
        #[cfg(test)]
        {
            self.prunes += 1;
        }
    }

    fn shrink_to_fit(&mut self) {
        self.set.shrink_to_fit();
        self.peak_capacity = self.set.capacity();
        #[cfg(test)]
        {
            self.shrinks += 1;
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.set.len()
    }

    #[cfg(test)]
    pub fn shrinks(&self) -> usize {
        self.shrinks
    }

    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.set.capacity()
    }
}

/// The role of the server column at `index` of a Table's definitions.
pub(crate) fn wire_role(index: usize, name: &str, format: &str) -> ColumnRole {
    if index == 0 && (name == "Name" || format == "name") {
        ColumnRole::Name
    } else if name.eq_ignore_ascii_case("age") {
        ColumnRole::Age
    } else {
        ColumnRole::Value
    }
}

/// How server cells map onto a kind's columns.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    /// The published columns, Namespace included.
    pub columns: Arc<[Column]>,
    /// Where each published column gets its cell in a Table row.
    sources: Box<[CellSource]>,
    replica: Option<ReplicaColumns>,
    pub format: ListFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellSource {
    Wire(usize),
    Namespace,
    Replicas,
    Aggregate,
    /// The row's `karpenter.sh/nodepool` label.
    NodePool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplicaColumns {
    kind: ReplicaKind,
    ready: Option<usize>,
    desired: Option<usize>,
    current: Option<usize>,
}

impl ReplicaColumns {
    fn new(kind: ReplicaKind, defs: &[WireColumn]) -> Self {
        let index = |name| defs.iter().position(|d| d.name == name);
        Self {
            kind,
            ready: index("Ready"),
            desired: index("Desired"),
            current: index("Current"),
        }
    }

    fn facts(self, cells: &[Value], object: &WireItem) -> ReplicaFacts {
        if self.kind.needs_object() && (object.spec.is_some() || object.status.is_some()) {
            return ReplicaFacts::from_object(self.kind, object, object.metadata.generation);
        }
        let value = |index: Option<usize>| index.and_then(|i| cells.get(i));
        let count = |index| value(index).and_then(Value::as_i64).unwrap_or(0);
        let (ready, desired, current) = match self.kind {
            ReplicaKind::Deployment | ReplicaKind::StatefulSet => {
                let (ready, desired) = value(self.ready)
                    .and_then(Value::as_str)
                    .and_then(|text| text.split_once('/'))
                    .and_then(|(ready, desired)| Some((ready.parse().ok()?, desired.parse().ok()?)))
                    .unwrap_or_default();
                (ready, desired, desired)
            }
            _ => (count(self.ready), count(self.desired), count(self.current)),
        };
        let mut facts = ReplicaFacts::from_cells(self.kind, ready, desired, current);
        facts.generation = object.metadata.generation;
        facts
    }

    /// Inserts Ready at the first raw count, followed by the raw counts in server order.
    fn add_column(self, columns: &mut Vec<(Column, CellSource)>) {
        let replaced: &[&str] = match self.kind {
            ReplicaKind::ReplicaSet | ReplicaKind::ReplicationController => {
                &["Desired", "Current", "Ready"]
            }
            ReplicaKind::DaemonSet => &["Desired", "Current", "Ready", "Up-to-date", "Available"],
            ReplicaKind::Deployment => &["Ready", "Up-to-date", "Available"],
            ReplicaKind::StatefulSet => &["Ready"],
        };
        let matches = |c: &Column| replaced.contains(&&*c.name);
        let ready = (
            Column {
                description: "Ready replicas and rollout status".into(),
                ..Column::synthetic("Ready", ColumnType::Other, ColumnRole::Ready)
            },
            CellSource::Replicas,
        );
        if replaced
            .iter()
            .all(|&name| columns.iter().any(|(c, _)| &*c.name == name))
        {
            let at = columns.iter().position(|(c, _)| matches(c)).unwrap();
            let counts: Vec<_> = columns
                .extract_if(at.., |(c, _)| matches(c))
                .map(|(mut c, source)| {
                    c.priority = c.priority.max(1);
                    (c, source)
                })
                .collect();
            columns.splice(at..at, std::iter::once(ready).chain(counts));
        } else {
            // the server's own Ready must not show beside Flint's, so it joins the wide columns
            for (column, _) in columns.iter_mut().filter(|(c, _)| matches(c)) {
                column.priority = column.priority.max(1);
            }
            let at = columns
                .iter()
                .take_while(|(c, _)| matches!(c.role, ColumnRole::Name | ColumnRole::Namespace))
                .count();
            columns.insert(at, ready);
        }
    }
}

impl Layout {
    /// The layout for a Table's column definitions. `previous` is reused when the columns did not
    /// change, so every snapshot shares one allocation.
    pub fn from_table(
        defs: &[WireColumn],
        namespaced: bool,
        replica: Option<ReplicaKind>,
        namespace_totals: bool,
        node_pool: bool,
        previous: Option<&Layout>,
    ) -> Layout {
        let mut columns: Vec<_> = defs
            .iter()
            .enumerate()
            .map(|(i, d)| {
                (
                    Column {
                        name: d.name.as_str().into(),
                        ty: ColumnType::parse(&d.ty),
                        format: d.format.as_str().into(),
                        description: d.description.as_str().into(),
                        priority: d.priority,
                        role: wire_role(i, &d.name, &d.format),
                    },
                    CellSource::Wire(i),
                )
            })
            .collect();
        if namespaced {
            let at = usize::from(
                columns
                    .first()
                    .is_some_and(|(c, _)| c.role == ColumnRole::Name),
            );
            columns.insert(
                at,
                (
                    Column::synthetic("Namespace", ColumnType::String, ColumnRole::Namespace),
                    CellSource::Namespace,
                ),
            );
        }
        if namespace_totals {
            columns.extend(namespace_columns().map(|column| (column, CellSource::Aggregate)));
        }
        let replica = replica.map(|kind| ReplicaColumns::new(kind, defs));
        if let Some(replica) = replica {
            replica.add_column(&mut columns);
        }
        if node_pool {
            add_node_pool_column(&mut columns);
        }
        let (columns, sources): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
        let columns = match previous {
            Some(p) if p.format == ListFormat::Table && *p.columns == *columns => p.columns.clone(),
            _ => columns.into(),
        };
        Layout {
            columns,
            sources: sources.into_boxed_slice(),
            replica,
            format: ListFormat::Table,
        }
    }

    /// Name, Namespace (for namespaced kinds) and Age, for servers that return no Table.
    pub fn fallback(namespaced: bool, namespace_totals: bool) -> Layout {
        let mut columns = vec![Column::synthetic(
            "Name",
            ColumnType::String,
            ColumnRole::Name,
        )];
        if namespaced {
            columns.push(Column::synthetic(
                "Namespace",
                ColumnType::String,
                ColumnRole::Namespace,
            ));
        }
        columns.push(Column::synthetic("Age", ColumnType::Date, ColumnRole::Age));
        if namespace_totals {
            columns.extend(namespace_columns());
        }
        Layout {
            columns: columns.into(),
            sources: Box::new([]),
            replica: None,
            format: ListFormat::Fallback,
        }
    }

    fn cells(
        &self,
        mut wire_cells: Vec<Value>,
        mut facts: Option<ReplicaFacts>,
        node_pool: Option<&str>,
        interner: &mut Interner,
        now: i64,
    ) -> Box<[Cell]> {
        if self.format == ListFormat::Fallback {
            return self
                .columns
                .iter()
                .map(|c| match c.role {
                    ColumnRole::Name => Cell::Name,
                    ColumnRole::Namespace => Cell::Namespace,
                    ColumnRole::Age => Cell::Age,
                    _ => Cell::Null,
                })
                .collect();
        }
        self.columns
            .iter()
            .zip(&self.sources)
            .map(|(column, source)| match *source {
                CellSource::Namespace => Cell::Namespace,
                CellSource::Aggregate => Cell::Null,
                CellSource::NodePool => {
                    node_pool.map_or(Cell::Null, |pool| Cell::Text(interner.intern(pool)))
                }
                CellSource::Replicas => {
                    Cell::Replicas(Box::new(facts.take().expect("replica facts")))
                }
                CellSource::Wire(i) => {
                    let value = wire_cells
                        .get_mut(i)
                        .map(std::mem::take)
                        .unwrap_or(Value::Null);
                    cell(value, column.ty, column.role, interner, now)
                }
            })
            .collect()
    }
}

/// Inserts the NodePool column before Age, or last when there is no Age.
fn add_node_pool_column(columns: &mut Vec<(Column, CellSource)>) {
    let pool = (
        Column {
            description: "The Karpenter NodePool the node came from".into(),
            ..Column::synthetic("NodePool", ColumnType::String, ColumnRole::NodePool)
        },
        CellSource::NodePool,
    );
    let at = columns
        .iter()
        .position(|(c, _)| c.role == ColumnRole::Age)
        .unwrap_or(columns.len());
    columns.insert(at, pool);
}

fn cell(value: Value, ty: ColumnType, role: ColumnRole, interner: &mut Interner, now: i64) -> Cell {
    match role {
        ColumnRole::Name => return Cell::Name,
        ColumnRole::Age => return Cell::Age,
        _ => {}
    }
    match value {
        Value::Null => Cell::Null,
        Value::Bool(b) => Cell::Bool(b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Cell::Int(i),
            None => Cell::Float(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) if ty == ColumnType::Date => match parse_timestamp(&s) {
            Some(t) => Cell::Time(t),
            None => match parse_human_duration(&s) {
                Some(d) => Cell::Time(now - d),
                None => Cell::Text(interner.intern(&s)),
            },
        },
        Value::String(s) => Cell::Text(interner.intern(&s)),
        other => Cell::Text(interner.intern(&other.to_string())),
    }
}

/// Builds a row from an object's metadata and its server cells. `None` without a name (a
/// bookmark's fake row, for example).
fn build_row(
    layout: &Layout,
    kind: RowKind<'_>,
    object: WireItem,
    cells: Vec<Value>,
    interner: &mut Interner,
    now: i64,
) -> Option<Row> {
    let facts = layout.replica.map(|replica| replica.facts(&cells, &object));
    let meta = object.metadata;
    let manager = row_manager(kind, &meta);
    let nodes = kind.is_nodes();
    let node_pool = meta
        .labels
        .as_ref()
        .and_then(|labels| labels.get(karpenter_protect::NODE_POOL_LABEL))
        .filter(|pool| nodes && !pool.is_empty())
        .cloned();
    let protected = nodes && row_protected(&meta, node_pool.as_deref());
    let hold = row_hold(kind, &meta);
    let name = meta.name.filter(|n| !n.is_empty())?;
    let namespace = meta
        .namespace
        .filter(|n| !n.is_empty())
        .map(|n| interner.intern(&n));
    let uid = match meta.uid.filter(|u| !u.is_empty()) {
        Some(uid) => uid.into_boxed_str(),
        None => match &namespace {
            Some(ns) => format!("{ns}/{name}").into_boxed_str(),
            None => name.clone().into_boxed_str(),
        },
    };
    let mut labels: Vec<_> = meta
        .labels
        .unwrap_or_default()
        .iter()
        .filter(|(k, _)| {
            k.as_str() != gitops::ROW_MANAGER_KEY
                && k.as_str() != karpenter_protect::ROW_PROTECTED_KEY
                && k.as_str() != autoscaler_hold::ROW_HELD_KEY
        })
        .map(|(k, v)| (interner.intern(k), interner.intern(v)))
        .collect();
    if protected {
        labels.push((
            interner.intern(karpenter_protect::ROW_PROTECTED_KEY),
            interner.intern("true"),
        ));
    }
    if let Some(hold) = hold {
        labels.push((
            interner.intern(autoscaler_hold::ROW_HELD_KEY),
            interner.intern(&hold.to_row()),
        ));
    }
    if let Some(manager) = manager {
        labels.push((
            interner.intern(gitops::ROW_MANAGER_KEY),
            interner.intern(&manager),
        ));
    }
    let controller_owner = meta
        .owner_references
        .into_iter()
        .flatten()
        .find(|owner| owner.controller == Some(true))
        .map(|owner| ControllerOwner {
            group: interner.intern(crate::discovery::api_group(&owner.api_version)),
            kind: interner.intern(&owner.kind),
            uid: interner.intern(&owner.uid),
        });
    Some(Row {
        uid,
        name: name.into_boxed_str(),
        namespace,
        resource_version: meta.resource_version.unwrap_or_default().into_boxed_str(),
        generation: meta.generation,
        created: meta.creation_timestamp.as_deref().and_then(parse_timestamp),
        labels: labels.into_boxed_slice(),
        controller_owner,
        cells: layout.cells(cells, facts, node_pool.as_deref(), interner, now),
    })
}

/// The discovered group and kind of the rows being built. A Table row's own `kind` is
/// `PartialObjectMetadata`, so only discovery can say what it is. The default is unknown, and then
/// a tracking id is compared by namespace and name only.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RowKind<'a> {
    pub group: Option<&'a str>,
    pub kind: &'a str,
    pub replica: Option<ReplicaKind>,
}

impl<'a> RowKind<'a> {
    pub fn of(kind: &'a KindInfo) -> Self {
        RowKind {
            group: Some(kind.group()),
            kind: kind.kind(),
            replica: None,
        }
    }

    /// Whether the rows are core Nodes, which get the NodePool column and protection marker.
    pub fn is_nodes(self) -> bool {
        is_nodes(self.group, self.kind)
    }
}

/// Whether `group` and `kind` name core Nodes.
pub(crate) fn is_nodes(group: Option<&str>, kind: &str) -> bool {
    group == Some("") && kind == "Node"
}

/// The owners `meta` names, as their kinds and API versions.
fn row_owners(meta: &WireMeta) -> impl Iterator<Item = (&str, &str)> {
    meta.owner_references
        .iter()
        .flatten()
        .map(|owner| (owner.kind.as_str(), owner.api_version.as_str()))
}

/// Whether the node `meta` describes, of the NodePool `pool`, is protected from Karpenter
/// disruption, as [`karpenter_protect::state`] reads a whole object.
fn row_protected(meta: &WireMeta, pool: Option<&str>) -> bool {
    let annotation = meta
        .annotations
        .as_ref()
        .and_then(|a| a.karpenter_do_not_disrupt.as_deref());
    karpenter_protect::protects(pool, annotation, row_owners(meta))
}

/// The pause or hold of the autoscaler `meta` describes.
fn row_hold(kind: RowKind<'_>, meta: &WireMeta) -> Option<RowHold> {
    let annotations = meta.annotations.as_ref()?;
    RowHold::of(
        kind.group,
        kind.kind,
        |key| annotations.hold_marker(key),
        row_owners(meta),
    )
}

/// Who manages the object `meta` describes, as text.
fn row_manager(kind: RowKind<'_>, meta: &WireMeta) -> Option<String> {
    let name = meta.name.as_deref().filter(|n| !n.is_empty())?;
    let identity = gitops::Identity {
        group: kind.group,
        kind: kind.kind,
        namespace: meta.namespace.as_deref().filter(|n| !n.is_empty()),
        name,
    };
    let annotation = |key: &str| meta.annotations.as_ref()?.gitops_marker(key);
    let manager = gitops::managed_by(
        &identity,
        |key: &str| {
            let label = meta.labels.as_ref().and_then(|l| l.get(key));
            label.map(String::as_str).or_else(|| annotation(key))
        },
        annotation,
    )?;
    Some(manager.to_string())
}

/// The layout `object` asks for, if it differs from `current`: its column definitions, or the
/// fallback layout when it is not a Table. `None` keeps `current`. Columns equal to the current
/// ones reuse its allocation, so callers can compare layouts with [`Arc::ptr_eq`].
pub(crate) fn next_layout(
    object: &WireObject,
    namespaced: bool,
    replica: Option<ReplicaKind>,
    namespace_totals: bool,
    node_pool: bool,
    current: Option<&Layout>,
) -> Option<Layout> {
    if object.is_table() {
        let defs = object
            .column_definitions
            .as_deref()
            .filter(|d| !d.is_empty())?;
        let next = Layout::from_table(
            defs,
            namespaced,
            replica,
            namespace_totals,
            node_pool,
            current,
        );
        let same = current.is_some_and(|c| {
            Arc::ptr_eq(&c.columns, &next.columns)
                && c.sources == next.sources
                && c.replica == next.replica
        });
        return (!same).then_some(next);
    }
    current
        .is_none_or(|l| l.format != ListFormat::Fallback)
        .then(|| Layout::fallback(namespaced, namespace_totals))
}

/// The rows of one list response or watch event, built with `layout` (from [`next_layout`]).
/// Empty when no layout is known yet: a Table's cells cannot be mapped without one.
pub(crate) fn rows_with(
    object: WireObject,
    kind: RowKind<'_>,
    layout: Option<&Layout>,
    interner: &mut Interner,
    now: i64,
) -> Vec<Row> {
    let Some(layout) = layout else {
        return Vec::new();
    };
    if object.is_table() {
        return object
            .rows
            .unwrap_or_default()
            .into_iter()
            .filter_map(|r| {
                build_row(
                    layout,
                    kind,
                    r.object.unwrap_or_default(),
                    r.cells,
                    interner,
                    now,
                )
            })
            .collect();
    }
    match object.items {
        // A plain `*List`.
        Some(items) => items
            .into_iter()
            .filter_map(|i| build_row(layout, kind, i, Vec::new(), interner, now))
            .collect(),
        // A plain object (fallback watch event).
        None => build_row(
            layout,
            kind,
            WireItem {
                metadata: object.metadata,
                ..WireItem::default()
            },
            Vec::new(),
            interner,
            now,
        )
        .into_iter()
        .collect(),
    }
}

/// [`next_layout`] then [`rows_with`], updating `layout` in place.
pub(crate) fn object_rows(
    object: WireObject,
    namespaced: bool,
    kind: RowKind<'_>,
    layout: &mut Option<Layout>,
    interner: &mut Interner,
    now: i64,
) -> Vec<Row> {
    if let Some(next) = next_layout(
        &object,
        namespaced,
        kind.replica,
        false,
        kind.is_nodes(),
        layout.as_ref(),
    ) {
        *layout = Some(next);
    }
    rows_with(object, kind, layout.as_ref(), interner, now)
}

// ---------------------------------------------------------------------------------------------
// Requests

/// Why a list or watch request failed, by what the caller should do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchError {
    /// 410: the resource version or continue token is too old. Relist.
    Expired(String),
    /// 405: the API cannot do this (metrics.k8s.io cannot watch). Poll instead.
    MethodNotAllowed(String),
    /// 403: the user may not do this. Can be transient while an API server's authorizer warms
    /// up after a restart, so callers retry a few times before trusting it.
    Denied(String),
    /// 404: the API is not served (a CRD was deleted, or is being recreated).
    NotFound(String),
    /// 400 or 422: the server rejected a parameter (streaming lists on a server without them).
    Invalid(String),
    Other(String),
}

impl FetchError {
    /// A failed request to `target`'s server, in [`ClusterError::kube`]'s words.
    pub fn from_kube(err: kube::Error, target: &cluster::Target) -> Self {
        PageError::from_kube(err).into_fetch(target)
    }

    pub fn from_code(code: u16, message: String) -> Self {
        Self::from_kind(ApiErrorKind::from_code(code), message)
    }

    fn from_kind(kind: ApiErrorKind, message: String) -> Self {
        match kind {
            ApiErrorKind::Gone => FetchError::Expired(message),
            ApiErrorKind::MethodNotAllowed => FetchError::MethodNotAllowed(message),
            ApiErrorKind::Forbidden => FetchError::Denied(message),
            ApiErrorKind::NotFound => FetchError::NotFound(message),
            ApiErrorKind::BadRequest | ApiErrorKind::UnprocessableEntity => {
                FetchError::Invalid(message)
            }
            ApiErrorKind::Unauthorized | ApiErrorKind::Other => FetchError::Other(message),
        }
    }

    pub fn message(&self) -> &str {
        match self {
            FetchError::Expired(m)
            | FetchError::MethodNotAllowed(m)
            | FetchError::Denied(m)
            | FetchError::NotFound(m)
            | FetchError::Invalid(m)
            | FetchError::Other(m) => m,
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// The collection URL of a kind, across all namespaces (`None`) or in one.
pub(crate) fn collection_path(
    kind: &KindInfo,
    namespace: Option<&str>,
) -> Result<String, PathError> {
    let namespace = namespace.filter(|_| kind.namespaced);
    api_path::validate_resource_path(&kind.resource, namespace, None)?;
    Ok(DynamicObject::url_path(&kind.resource, namespace))
}

/// How much of each object a Table should carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Include {
    Metadata,
    Object,
}

impl Include {
    pub fn for_watch(kind: &KindInfo) -> Self {
        if ReplicaKind::detect(Some(kind.group()), kind.kind())
            .is_some_and(ReplicaKind::needs_object)
        {
            Self::Object
        } else {
            Self::Metadata
        }
    }
}

/// Turns a kube request into a Table request with the Table Accept header and `includeObject`.
pub(crate) fn as_table_request(
    mut req: http::Request<Vec<u8>>,
    include: Include,
) -> Result<http::Request<Vec<u8>>, FetchError> {
    let include = match include {
        Include::Metadata => "Metadata",
        Include::Object => "Object",
    };
    let separator = if req.uri().query().is_some() {
        '&'
    } else {
        '?'
    };
    let uri = format!("{}{separator}includeObject={include}", req.uri());
    *req.uri_mut() = uri
        .parse()
        .map_err(|e| FetchError::Other(format!("bad request URI: {e}")))?;
    req.headers_mut().insert(
        "accept",
        TABLE_ACCEPT
            .parse()
            .map_err(|e| FetchError::Other(format!("bad header: {e}")))?,
    );
    Ok(req)
}

/// Why a page request failed: how the API classified it ([`ApiErrorKind::Other`] when there
/// was no API status) and the error, which can still be told whose server it was
/// ([`ClusterError::for_target`]).
#[derive(Debug)]
pub(crate) struct PageError {
    pub kind: ApiErrorKind,
    pub error: ClusterError,
}

impl PageError {
    fn from_kube(err: kube::Error) -> Self {
        let kind = ApiError::from_kube(&err).map_or(ApiErrorKind::Other, |api| api.kind());
        PageError {
            kind,
            error: ClusterError::kube(err),
        }
    }

    /// The error as the watch engine sorts it, naming `target`'s server. Text from the server or
    /// kube stays whole, so that whatever displays it can hide values before shortening it.
    pub fn into_fetch(self, target: &cluster::Target) -> FetchError {
        let message = match self.error {
            ClusterError::Api(message)
            | ClusterError::Kube(message)
            | ClusterError::SignIn(message) => message,
            other => other.for_target(target).summary().to_string(),
        };
        FetchError::from_kind(self.kind, message)
    }
}

impl From<FetchError> for PageError {
    fn from(err: FetchError) -> Self {
        PageError {
            kind: ApiErrorKind::Other,
            error: ClusterError::Kube(err.to_string()),
        }
    }
}

/// One page of a Table list.
pub(crate) async fn fetch_page(
    client: &Client,
    path: &str,
    params: &ListParams,
    include: Include,
) -> Result<WireObject, PageError> {
    let req = Request::new(path)
        .list(params)
        .map_err(|e| FetchError::Other(cluster::error_chain(&e)))?;
    let req = as_table_request(req, include)?;
    let object: WireObject = client.request(req).await.map_err(PageError::from_kube)?;
    if object.is_status() {
        return Err(PageError {
            kind: ApiErrorKind::from_code(object.code.unwrap_or(0)),
            error: ClusterError::Api(object.status_message()),
        });
    }
    Ok(object)
}

/// One page of a one-shot Table list.
#[derive(Debug, Clone)]
pub struct TablePage {
    pub columns: Arc<[Column]>,
    /// In server order (namespace, then name).
    pub rows: Vec<Row>,
    pub format: ListFormat,
    pub more: bool,
    /// Pass as [`ListQuery::continue_token`] to fetch the next page.
    pub continue_token: Option<String>,
}

/// Lists a kind once, as a Table: the columns `kubectl get` shows, CRD printer columns included.
/// Falls back to name/namespace/age columns when the server returns no Table. For live lists use
/// the watch manager instead ([`crate::CoreHandle::subscribe`]).
pub async fn list_table(
    client: &Client,
    kind: &KindInfo,
    query: &ListQuery,
) -> Result<TablePage, ClusterError> {
    let path = collection_path(kind, query.namespace.as_deref())?;
    let mut object = fetch_page(client, &path, &query.to_params(), Include::Metadata)
        .await
        .map_err(|e| e.error)?;
    let token = object.metadata.continue_.take();
    let mut layout = None;
    let mut interner = Interner::default();
    let mut rows = object_rows(
        object,
        kind.namespaced,
        RowKind::of(kind),
        &mut layout,
        &mut interner,
        unix_now(),
    );
    let end = paging::enforce_limit(&mut rows, query.limit, token);
    let layout = layout.unwrap_or_else(|| Layout::fallback(kind.namespaced, false));
    Ok(TablePage {
        columns: layout.columns,
        rows,
        format: layout.format,
        more: end.more,
        continue_token: end.continue_token,
    })
}

#[cfg(test)]
#[path = "table_managed_tests.rs"]
mod managed_tests;

#[cfg(test)]
#[path = "table_replica_tests.rs"]
mod replica_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn column_keys_follow_the_role_not_the_header() {
        let value = |name: &str| Column {
            role: ColumnRole::Value,
            ..Column::synthetic(name, ColumnType::String, ColumnRole::Value)
        };
        assert_eq!(value("Restarts").key(), "server:Restarts");
        // A server column named like one of Flint's keeps its own key.
        assert_eq!(value("Namespace").key(), "server:Namespace");
        let age = Column::synthetic("Age", ColumnType::Date, ColumnRole::Age);
        assert_eq!(age.key(), "flint:age");
        let name = Column::synthetic("NAME", ColumnType::String, ColumnRole::Name);
        assert_eq!(name.key(), "flint:name");
        let ns = Column::synthetic("Namespace", ColumnType::String, ColumnRole::Namespace);
        assert_eq!(ns.key(), "flint:namespace");
    }

    /// A Table watch event or list, as the server sends it (see the spike).
    pub(crate) fn pod_table(
        rows: &[(&str, &str, &str, &str)],
        with_columns: bool,
        rv: &str,
    ) -> Value {
        let columns = json!([
            {"name":"Name","type":"string","format":"name","description":"","priority":0},
            {"name":"Ready","type":"string","format":"","description":"","priority":0},
            {"name":"Status","type":"string","format":"","description":"","priority":0},
            {"name":"Restarts","type":"string","format":"","description":"","priority":0},
            {"name":"Age","type":"string","format":"","description":"","priority":0},
            {"name":"Node","type":"string","format":"","description":"","priority":1}
        ]);
        let rows: Vec<Value> = rows
            .iter()
            .map(|(uid, ns, name, status)| {
                json!({
                    "cells": [name, "1/1", status, "0", "81s", "node-1"],
                    "object": {"kind":"PartialObjectMetadata","apiVersion":"meta.k8s.io/v1",
                        "metadata": {"name": name, "namespace": ns, "uid": uid, "resourceVersion": rv,
                            "creationTimestamp": "2026-01-01T00:00:00Z", "labels": {"app": "web"},
                            "annotations": {"big": "x".repeat(100)},
                            "managedFields": [{"manager":"kubectl","fieldsV1":{"f:spec":{}}}]}}
                })
            })
            .collect();
        json!({"kind":"Table","apiVersion":"meta.k8s.io/v1","metadata":{"resourceVersion": rv},
            "columnDefinitions": if with_columns { columns } else { Value::Null }, "rows": rows})
    }

    fn parse(v: Value) -> WireObject {
        serde_json::from_value(v).unwrap()
    }

    // covers UP-20
    #[test]
    fn table_rows_keep_identity_and_drop_heavy_metadata() {
        let mut layout = None;
        let mut interner = Interner::default();
        let rows = object_rows(
            parse(pod_table(&[("u1", "demo", "web-1", "Running")], true, "10")),
            true,
            RowKind::default(),
            &mut layout,
            &mut interner,
            1_767_225_700,
        );
        let layout = layout.unwrap();
        let names: Vec<&str> = layout.columns.iter().map(|c| &*c.name).collect();
        assert_eq!(
            names,
            [
                "Name",
                "Namespace",
                "Ready",
                "Status",
                "Restarts",
                "Age",
                "Node"
            ]
        );
        assert_eq!(layout.columns[5].role, ColumnRole::Age);
        assert_eq!(layout.columns[6].priority, 1);
        let row = &rows[0];
        assert_eq!(&*row.uid, "u1");
        assert_eq!(row.namespace.as_deref(), Some("demo"));
        assert_eq!(&*row.resource_version, "10");
        assert_eq!(row.created, Some(1_767_225_600));
        assert_eq!(row.label("app"), Some("web"));
        assert_eq!(row.cells[0], Cell::Name);
        assert_eq!(row.cells[1], Cell::Namespace);
        // Age is computed, never the server's frozen "81s".
        assert_eq!(row.cells[5], Cell::Age);
        assert_eq!(row.cell_text(5, 1_767_225_700), "1m");
        assert_eq!(row.cell_text(3, 0), "Running");
    }

    #[test]
    fn list_and_watch_rows_keep_only_the_controller_owner() {
        let mut table = pod_table(
            &[
                ("u1", "demo", "controlled", "Running"),
                ("u2", "demo", "uncontrolled", "Running"),
            ],
            true,
            "10",
        );
        table["rows"][0]["object"]["metadata"]["ownerReferences"] = json!([
            {"kind": "Deployment", "uid": "non-controller", "controller": false},
            {"kind": "ReplicaSet", "uid": "controller", "controller": true}
        ]);
        table["rows"][1]["object"]["metadata"]["ownerReferences"] =
            json!([{"kind": "Deployment", "uid": "flag-omitted"}]);
        let mut layout = None;
        let mut interner = Interner::default();
        let rows = object_rows(
            parse(table.clone()),
            true,
            RowKind::default(),
            &mut layout,
            &mut interner,
            0,
        );
        let owner = rows[0].controller_owner.as_ref().unwrap();
        assert_eq!((&*owner.kind, &*owner.uid), ("ReplicaSet", "controller"));
        assert!(rows[1].controller_owner.is_none());

        table["rows"] = json!([table["rows"][0].clone()]);
        table["columnDefinitions"] = Value::Null;
        let updated = object_rows(
            parse(table),
            true,
            RowKind::default(),
            &mut layout,
            &mut interner,
            0,
        );
        let watched_owner = updated[0].controller_owner.as_ref().unwrap();
        assert!(Arc::ptr_eq(&owner.kind, &watched_owner.kind));
        assert!(Arc::ptr_eq(&owner.uid, &watched_owner.uid));
    }

    #[test]
    fn table_rows_parse_and_intern_controller_api_groups() {
        let mut table = pod_table(
            &[
                ("u1", "demo", "built-in", "Running"),
                ("u2", "demo", "custom-1", "Running"),
                ("u3", "demo", "custom-2", "Running"),
                ("u4", "demo", "core", "Running"),
            ],
            true,
            "10",
        );
        for (i, api_version) in ["apps/v1", "example.com/v1", "example.com/v2", "v1"]
            .into_iter()
            .enumerate()
        {
            table["rows"][i]["object"]["metadata"]["ownerReferences"] = json!([
                {"apiVersion": "other.example.com/v1", "kind": "Other", "uid": "other"},
                {"apiVersion": api_version, "kind": "Deployment", "uid": "owner", "controller": true}
            ]);
        }
        let rows = object_rows(
            parse(table),
            true,
            RowKind::default(),
            &mut None,
            &mut Interner::default(),
            0,
        );
        let group = |i: usize| &rows[i].controller_owner.as_ref().unwrap().group;
        assert_eq!(group(0).as_ref(), "apps");
        assert_eq!(group(1).as_ref(), "example.com");
        assert!(Arc::ptr_eq(group(1), group(2)));
        assert!(group(3).is_empty());
    }

    // covers UP-20: a watch that keeps resuming through churn does not keep dead strings (#257).
    #[test]
    fn interned_strings_stay_bounded_through_steady_churn() {
        let mut interner = Interner::default();
        // Strings rows still use.
        let live: Vec<Arc<str>> = (0..10_000)
            .map(|i| interner.intern(&format!("live-{i}")))
            .collect();
        interner.prune();
        let bound = 2 * live.len() + PRUNE_MIN;
        // Pods come and go, each with strings of its own, dropped at once.
        let churn = 200_000;
        let mut largest = 0;
        for i in 0..churn {
            drop(interner.intern(&format!("gone-{i}")));
            largest = largest.max(interner.len());
        }
        assert!(largest < bound, "{largest} strings, bound {bound}");
        // The live ones are all still there.
        for s in &live {
            assert!(Arc::ptr_eq(s, &interner.intern(s)));
        }
        // Amortised: one prune per `max(PRUNE_MIN, kept)` new strings, not one per insert. The
        // count is the automatic prune while the live strings came in, the explicit one, and
        // one per `max(PRUNE_MIN, kept)` of the churn.
        assert!(
            interner.prunes <= 1 + churn / PRUNE_MIN.max(live.len()) + 1,
            "{} prunes for {churn} inserts",
            interner.prunes
        );
    }

    // covers UP-20
    #[test]
    fn a_prune_after_a_drop_gives_the_table_back() {
        let mut interner = Interner::default();
        let many: Vec<Arc<str>> = (0..100_000)
            .map(|i| interner.intern(&format!("s-{i}")))
            .collect();
        let big = interner.set.capacity();
        drop(many);
        interner.prune();
        assert_eq!(interner.len(), 0);
        assert!(
            interner.set.capacity() < big / 4,
            "{}",
            interner.set.capacity()
        );
    }

    // covers UP-20: a relist after a big drop gives the table back, as a prune does (#295).
    #[test]
    fn a_relist_after_a_drop_gives_the_table_back() {
        let mut interner = Interner::default();
        interner.begin_relist();
        // Held by rows, so no prune drops them meanwhile.
        let rows: Vec<Arc<str>> = (0..100_000)
            .map(|i| interner.intern(&format!("s-{i}")))
            .collect();
        let big = interner.set.capacity();
        interner.begin_relist();
        let kept = interner.intern("s-1");
        interner.keep_relisted();
        // The old snapshot still holds the rest; the interner lets go of them anyway.
        assert_eq!(interner.len(), 1);
        drop(rows);
        assert!(Arc::ptr_eq(&kept, &interner.intern("s-1")));
        assert!(
            interner.set.capacity() < big / 4,
            "{}",
            interner.set.capacity()
        );
    }

    // covers UP-20: a scale-down well under PRUNE_MIN strings gives the table back too.
    #[test]
    fn a_small_relist_after_a_drop_gives_the_table_back() {
        let mut interner = Interner::default();
        interner.begin_relist();
        let rows: Vec<Arc<str>> = (0..3_000)
            .map(|i| interner.intern(&format!("s-{i}")))
            .collect();
        let big = interner.set.capacity();
        interner.begin_relist();
        for s in &rows[..10] {
            interner.intern(s);
        }
        interner.keep_relisted();
        assert_eq!(interner.len(), 10);
        assert!(
            interner.set.capacity() < big / 4,
            "{}",
            interner.set.capacity()
        );
        // A relist that keeps most of what it had keeps its table.
        let kept = interner.set.capacity();
        interner.begin_relist();
        for s in &rows[..10] {
            interner.intern(s);
        }
        interner.keep_relisted();
        assert_eq!(interner.set.capacity(), kept);
    }

    // covers UP-20: a kind scaled down in steps, each keeping more than half its strings, still
    // gives the table back once it is well over what is left, below PRUNE_MIN strings too.
    #[test]
    fn a_gradual_scale_down_gives_the_table_back() {
        for n in [16 * PRUNE_MIN, 3 * PRUNE_MIN] {
            let mut interner = Interner::default();
            interner.begin_relist();
            let rows: Vec<Arc<str>> = (0..n).map(|i| interner.intern(&format!("s-{i}"))).collect();
            let big = interner.set.capacity();
            // Each relist keeps 60% of the one before.
            let mut keep = n;
            while keep > 20 {
                keep = keep * 6 / 10;
                interner.begin_relist();
                for s in &rows[..keep] {
                    interner.intern(s);
                }
                interner.keep_relisted();
                assert_eq!(interner.len(), keep);
            }
            let cap = interner.set.capacity();
            assert!(cap <= 4 * keep.max(16), "{n}: {cap} of {big} for {keep}");
        }
    }

    #[test]
    fn a_dense_relist_gives_back_its_allocation_after_a_scale_down() {
        let mut interner = Interner::default();
        interner.begin_relist();
        let rows: Vec<_> = (0..3_500)
            .map(|i| interner.intern(&format!("s-{i}")))
            .collect();
        interner.keep_relisted();

        let keep = 700;
        let relist = |interner: &mut Interner| {
            interner.begin_relist();
            for s in &rows[..keep] {
                interner.intern(s);
            }
            interner.keep_relisted();
            assert_eq!(interner.len(), keep);
        };
        relist(&mut interner);
        let compact_capacity = interner.set.capacity();
        assert!(compact_capacity <= 4 * keep);

        relist(&mut interner);
        assert_eq!(interner.set.capacity(), compact_capacity);

        // Clearing removes tombstones and leaves the allocation in place.
        interner.set.clear();
        assert_eq!(interner.set.capacity(), compact_capacity);
    }

    #[test]
    fn relists_with_constant_size_and_full_turnover_do_not_shrink_and_regrow() {
        // Around the table's growth steps, and on both sides of PRUNE_MIN.
        for size in [
            700,
            PRUNE_MIN,
            PRUNE_MIN * 3 / 2,
            7_167,
            7_168,
            14_335,
            20_000,
        ] {
            let mut interner = Interner::default();
            let mut rows = Vec::new();
            for poll in 0..40 {
                interner.begin_relist();
                let next: Vec<Arc<str>> = (0..size)
                    .map(|i| interner.intern(&format!("s-{poll}-{i}")))
                    .collect();
                interner.keep_relisted();
                assert_eq!(interner.len(), size);
                rows = next;
            }
            drop(rows);
            assert_eq!(interner.shrinks, 0, "{size} strings");
        }
    }

    #[test]
    fn a_relist_that_discards_most_of_its_rows_gives_back_its_allocation() {
        let mut interner = Interner::default();
        interner.begin_relist();
        let rows: Vec<Arc<str>> = (0..100_000)
            .map(|i| interner.intern(&format!("s-{i}")))
            .collect();
        let big = interner.set.capacity();
        interner.remark(rows[..1].iter());
        interner.keep_relisted();
        assert_eq!(interner.len(), 1);
        assert!(interner.set.capacity() < big / 100);
    }

    #[test]
    fn remarking_a_constant_size_list_does_not_shrink_and_regrow() {
        let size = 7_167;
        let mut interner = Interner::default();
        let mut rows = Vec::new();
        for poll in 0..40 {
            interner.begin_relist();
            let next: Vec<Arc<str>> = (0..size)
                .map(|i| interner.intern(&format!("s-{poll}-{i}")))
                .collect();
            interner.remark(next.iter());
            interner.keep_relisted();
            assert_eq!(interner.len(), size);
            rows = next;
        }
        drop(rows);
        assert_eq!(interner.shrinks, 0);
    }

    // covers UP-20: strings grown by watch events count even once their rows are gone, so a
    // relist after a big drop still gives the table back.
    #[test]
    fn watch_growth_counts_towards_the_shrink_mark_after_its_rows_are_deleted() {
        let mut interner = Interner::default();
        interner.begin_relist();
        interner.keep_relisted();
        let watched: Vec<Arc<str>> = (0..3_000)
            .map(|i| interner.intern(&format!("s-{i}")))
            .collect();
        let big = interner.set.capacity();
        drop(watched);
        interner.begin_relist();
        let kept = interner.intern("s-1");
        interner.keep_relisted();
        assert_eq!(interner.shrinks, 1);
        assert!(interner.set.capacity() < big / 4);
        drop(kept);
    }

    // covers UP-20: a string pruned during a relist and asked for again counts once.
    #[test]
    fn a_pruned_string_asked_for_again_counts_once() {
        let size = 700;
        let mut interner = Interner::default();
        interner.begin_relist();
        let names = |interner: &mut Interner| -> Vec<Arc<str>> {
            (0..size)
                .map(|i| interner.intern(&format!("s-{i}")))
                .collect()
        };
        drop(names(&mut interner));
        interner.prune();
        assert_eq!(interner.len(), 0);
        let again = names(&mut interner);
        interner.remark(again.iter());
        assert_eq!(interner.high, size);
        interner.keep_relisted();
        assert_eq!(interner.shrinks, 0);
    }

    // covers UP-20: what was marked before a prune still counts as a list held at once.
    #[test]
    fn the_most_strings_marked_at_once_survive_a_prune() {
        let mut interner = Interner::default();
        interner.begin_relist();
        let big: Vec<Arc<str>> = (0..3_000)
            .map(|i| interner.intern(&format!("s-{i}")))
            .collect();
        let kept = big[0].clone();
        drop(big);
        interner.prune();
        assert_eq!(interner.incoming, 1);
        interner.remark(std::iter::once(&kept));
        assert_eq!(interner.high, 3_000);
    }

    #[test]
    fn a_relist_that_stays_large_keeps_its_allocation() {
        let mut interner = Interner::default();
        interner.begin_relist();
        let rows: Vec<_> = (0..3 * PRUNE_MIN)
            .map(|i| interner.intern(&format!("s-{i}")))
            .collect();
        interner.keep_relisted();
        let capacity = interner.set.capacity();

        let keep = 2 * PRUNE_MIN;
        interner.begin_relist();
        for s in &rows[..keep] {
            interner.intern(s);
        }
        interner.keep_relisted();
        assert_eq!(interner.len(), keep);
        interner.set.clear();
        assert_eq!(interner.set.capacity(), capacity);
    }

    // covers UP-20
    #[test]
    fn only_the_first_event_has_column_definitions() {
        let mut layout = None;
        let mut interner = Interner::default();
        object_rows(
            parse(pod_table(&[("u1", "demo", "a", "Running")], true, "1")),
            true,
            RowKind::default(),
            &mut layout,
            &mut interner,
            0,
        );
        let first = layout.clone().unwrap().columns;
        let rows = object_rows(
            parse(pod_table(&[("u2", "demo", "b", "Pending")], false, "2")),
            true,
            RowKind::default(),
            &mut layout,
            &mut interner,
            0,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cell_text(3, 0), "Pending");
        assert!(Arc::ptr_eq(&first, &layout.as_ref().unwrap().columns));
        // Identical definitions again (every list page repeats them): still the same allocation.
        object_rows(
            parse(pod_table(&[("u3", "demo", "c", "Running")], true, "3")),
            true,
            RowKind::default(),
            &mut layout,
            &mut interner,
            0,
        );
        assert!(Arc::ptr_eq(&first, &layout.as_ref().unwrap().columns));
        // Repeated strings are shared between rows.
        assert!(interner.len() < 10, "{}", interner.len());
    }

    // covers UP-22
    #[test]
    fn crd_columns_keep_types() {
        let v = json!({"kind":"Table","metadata":{"resourceVersion":"5"},
            "columnDefinitions":[
                {"name":"Name","type":"string","format":"name","priority":0},
                {"name":"Size","type":"integer","format":"","priority":0},
                {"name":"Color","type":"string","format":"","priority":1},
                {"name":"Seen","type":"date","format":"","priority":0},
                {"name":"Age","type":"date","format":"","priority":0}],
            "rows":[{"cells":["w1",1,"red","5m","5s"],"object":{"metadata":{"name":"w1","uid":"x"}}}]});
        let mut layout = None;
        let rows = object_rows(
            parse(v),
            false,
            RowKind::default(),
            &mut layout,
            &mut Interner::default(),
            1000,
        );
        let layout = layout.unwrap();
        assert!(
            layout
                .columns
                .iter()
                .all(|c| c.role != ColumnRole::Namespace)
        );
        assert_eq!(layout.columns[1].ty, ColumnType::Integer);
        assert_eq!(rows[0].cells[1], Cell::Int(1));
        assert_eq!(rows[0].cells[3], Cell::Time(1000 - 300));
        assert_eq!(rows[0].cells[4], Cell::Age);
        assert_eq!(rows[0].cell_text(3, 1000 + 75), "6m");
    }

    fn node_table(rows: Vec<Value>) -> Value {
        json!({"kind":"Table","metadata":{"resourceVersion":"5"},
            "columnDefinitions":[
                {"name":"Name","type":"string","format":"name","priority":0},
                {"name":"Status","type":"string","format":"","priority":0},
                {"name":"Roles","type":"string","format":"","priority":0},
                {"name":"Age","type":"date","format":"","priority":0},
                {"name":"Version","type":"string","format":"","priority":0}],
            "rows": rows})
    }

    fn node_row(name: &str, metadata: Value) -> Value {
        let mut metadata = metadata;
        metadata["name"] = json!(name);
        metadata["uid"] = json!(format!("uid-{name}"));
        json!({"cells":[name,"Ready","<none>","5m","v1.31"],"object":{"metadata": metadata}})
    }

    fn node_rows(kind: RowKind<'_>, rows: Vec<Value>) -> (Layout, Vec<Row>) {
        let mut layout = None;
        let rows = object_rows(
            parse(node_table(rows)),
            false,
            kind,
            &mut layout,
            &mut Interner::default(),
            1000,
        );
        (layout.unwrap(), rows)
    }

    const NODES: RowKind<'static> = RowKind {
        group: Some(""),
        kind: "Node",
        replica: None,
    };

    #[test]
    fn node_lists_have_a_node_pool_column_from_karpenter_s_label() {
        let (layout, rows) = node_rows(
            NODES,
            vec![
                node_row("a", json!({"labels": {"karpenter.sh/nodepool": "general"}})),
                node_row("b", json!({"labels": {"karpenter.sh/nodepool": ""}})),
                node_row("c", json!({})),
            ],
        );
        let names: Vec<&str> = layout.columns.iter().map(|c| &*c.name).collect();
        assert_eq!(
            names,
            ["Name", "Status", "Roles", "NodePool", "Age", "Version"]
        );
        let pool = &layout.columns[3];
        assert_eq!(pool.role, ColumnRole::NodePool);
        assert_eq!(pool.key(), "flint:node-pool");
        assert_eq!(pool.priority, 0);
        assert_eq!(rows[0].cell_text(3, 0), "general");
        assert_eq!(rows[1].cells[3], Cell::Null);
        assert_eq!(rows[2].cells[3], Cell::Null);
        // The server's own cells keep their places around it.
        assert_eq!(rows[0].cells[4], Cell::Age);
        assert_eq!(rows[0].cell_text(5, 0), "v1.31");
    }

    #[test]
    fn other_lists_have_no_node_pool_column() {
        let labelled = vec![node_row(
            "a",
            json!({"labels": {"karpenter.sh/nodepool": "general"}}),
        )];
        let other = RowKind {
            group: Some("example.com"),
            kind: "Node",
            replica: None,
        };
        for kind in [RowKind::default(), other] {
            let (layout, _) = node_rows(kind, labelled.clone());
            assert!(
                layout
                    .columns
                    .iter()
                    .all(|c| c.role != ColumnRole::NodePool)
            );
        }
    }

    // #1428: the list's own metadata says an autoscaler is paused or held.
    #[test]
    fn an_autoscaler_row_says_whether_it_is_paused_or_held() {
        let rows = |group: &str, kind: &str, meta: Value| {
            let kind = RowKind {
                group: Some(group),
                kind,
                replica: None,
            };
            node_rows(kind, vec![node_row("web", meta)]).1
        };
        let hold = |rows: &[Row]| rows[0].hold();
        let paused = json!({"annotations": {"autoscaling.keda.sh/paused": "true"}});
        let scaled = rows("keda.sh", "ScaledObject", paused.clone());
        assert_eq!(hold(&scaled), Some(RowHold::Paused));
        let held = json!({"annotations": {"autoscaling.keda.sh/paused-replicas": "2"}});
        let scaled = rows("keda.sh", "ScaledObject", held);
        assert_eq!(hold(&scaled), Some(RowHold::Held(2)));
        let saved = r#"{"minReplicas":2,"maxReplicas":10,"heldReplicas":3}"#;
        let held = json!({"annotations": {"flint.dev/held-replicas": saved}});
        let hpa = rows("autoscaling", "HorizontalPodAutoscaler", held);
        assert_eq!(hold(&hpa), Some(RowHold::Saved(3)));
        // Another kind with the annotation is not held, and neither is a label posing as it.
        assert_eq!(hold(&rows("apps", "Deployment", paused)), None);
        let posing = json!({"labels": {"flint:autoscaler-held": "paused"}});
        assert_eq!(hold(&rows("keda.sh", "ScaledObject", posing)), None);
    }

    #[test]
    fn a_node_row_says_whether_karpenter_protection_holds_it() {
        let pool = json!({"karpenter.sh/nodepool": "general"});
        let protects = json!({"karpenter.sh/do-not-disrupt": "true"});
        let claim = json!([{"apiVersion": "karpenter.sh/v1", "kind": "NodeClaim",
                            "name": "c", "uid": "c"}]);
        let (_, rows) = node_rows(
            NODES,
            vec![
                node_row("labelled", json!({"labels": pool, "annotations": protects})),
                node_row(
                    "owned",
                    json!({"annotations": protects, "ownerReferences": claim}),
                ),
                node_row("unmanaged", json!({"annotations": protects})),
                node_row(
                    "not-true",
                    json!({"labels": pool,
                           "annotations": {"karpenter.sh/do-not-disrupt": "yes"}}),
                ),
                node_row("unprotected", json!({"labels": pool})),
                // A label of the marker's own name is not protection.
                node_row(
                    "forged",
                    json!({"labels": {"karpenter.sh/nodepool": "general",
                                      "flint:karpenter-protected": "true"}}),
                ),
            ],
        );
        let protected: Vec<&str> = rows
            .iter()
            .filter(|row| row.protected_from_disruption())
            .map(|row| &*row.name)
            .collect();
        assert_eq!(protected, ["labelled", "owned"]);

        // Only nodes are read for it.
        let (_, rows) = node_rows(
            RowKind::default(),
            vec![node_row(
                "pod-like",
                json!({"labels": pool, "annotations": protects}),
            )],
        );
        assert!(!rows[0].protected_from_disruption());
    }

    // covers UP-28
    #[test]
    fn non_table_responses_fall_back_to_name_namespace_age() {
        let list = json!({"kind":"PodMetricsList","metadata":{},
            "items":[{"metadata":{"name":"p","namespace":"demo","creationTimestamp":"2026-01-01T00:00:00Z"},
                      "containers":[{"name":"c","usage":{"cpu":"1m"}}]}]});
        let mut layout = None;
        let rows = object_rows(
            parse(list),
            true,
            RowKind::default(),
            &mut layout,
            &mut Interner::default(),
            0,
        );
        let layout = layout.unwrap();
        assert_eq!(layout.format, ListFormat::Fallback);
        let names: Vec<&str> = layout.columns.iter().map(|c| &*c.name).collect();
        assert_eq!(names, ["Name", "Namespace", "Age"]);
        assert_eq!(&*rows[0].uid, "demo/p", "no uid: keyed by namespace/name");
        assert_eq!(&*rows[0].cells, &[Cell::Name, Cell::Namespace, Cell::Age]);
        // A plain watch event object.
        let event = json!({"kind":"Widget","metadata":{"name":"w","uid":"u"},"spec":{}});
        let rows = object_rows(
            parse(event),
            false,
            RowKind::default(),
            &mut None,
            &mut Interner::default(),
            0,
        );
        assert_eq!(&*rows[0].uid, "u");
    }

    // covers UP-20
    #[test]
    fn bookmark_rows_are_never_rows() {
        let bookmark = json!({"kind":"Table","metadata":{"resourceVersion":"846"},"columnDefinitions":null,
            "rows":[{"cells":["","0/0","","0","<unknown>","<none>"],
            "object":{"kind":"PartialObjectMetadata","metadata":{"resourceVersion":"846",
                "annotations":{"k8s.io/initial-events-end":"true"}}}}]});
        let object = parse(bookmark);
        assert!(object.is_initial_events_end());
        let mut layout = Some(Layout::fallback(true, false));
        assert!(
            object_rows(
                object,
                true,
                RowKind::default(),
                &mut layout,
                &mut Interner::default(),
                0
            )
            .is_empty()
        );
        let plain = parse(pod_table(&[("u", "d", "n", "s")], true, "1"));
        assert!(!plain.is_initial_events_end());
    }

    #[test]
    fn list_ages_keep_one_precision_per_magnitude() {
        const DAY: i64 = 86_400;
        for (seconds, text) in [
            (-1, "<invalid>"),
            (0, "0s"),
            (59, "59s"),
            (60, "1m"),
            (9 * 60 + 15, "9m"),
            (3599, "59m"),
            (3600, "1h"),
            (78 * 60, "1h18m"),
            (3 * 3600 + 125, "3h2m"),
            (DAY - 1, "23h59m"),
            (DAY, "1d"),
            (4 * DAY + 12 * 3600, "4d12h"),
            (8 * DAY + 3599, "8d"),
            (365 * DAY - 1, "364d23h"),
            (365 * DAY, "1y"),
            (394 * DAY, "1y"),
            (395 * DAY, "1y1m"),
            (510 * DAY, "1y4m"),
            (730 * DAY - 1, "1y11m"),
            (730 * DAY, "2y"),
        ] {
            assert_eq!(list_age(seconds), text, "{seconds}");
        }
    }

    #[test]
    fn durations_round_trip_like_kubectl() {
        for (secs, text) in [
            (0, "0s"),
            (81, "81s"),
            (330, "5m30s"),
            (600, "10m"),
            (3 * 3600 + 120, "3h2m"),
            (30 * 3600, "30h"),
            (2 * 86_400 + 5 * 3600, "2d5h"),
            (40 * 86_400, "40d"),
            (3 * 365 * 86_400 + 45 * 86_400, "3y45d"),
        ] {
            assert_eq!(human_duration(secs), text);
            assert_eq!(parse_human_duration(text), Some(secs), "{text}");
        }
        assert_eq!(human_duration(-5), "<invalid>");
        assert_eq!(parse_human_duration("<unknown>"), None);
        assert_eq!(parse_human_duration("5"), None);
        assert_eq!(parse_human_duration(""), None);
    }

    #[test]
    fn status_errors_map_to_actions() {
        let expired = json!({"type":"ERROR","object":{"kind":"Status","apiVersion":"v1","metadata":{},
            "status":"Failure","message":"too old resource version: 1 (773)","reason":"Expired","code":410}});
        let event: WireEvent = serde_json::from_value(expired).unwrap();
        assert_eq!(event.ty, EventType::Error);
        assert!(event.object.is_status());
        let err = FetchError::from_code(event.object.code.unwrap(), event.object.status_message());
        assert!(matches!(err, FetchError::Expired(m) if m.contains("too old")));
        assert!(matches!(
            FetchError::from_code(405, String::new()),
            FetchError::MethodNotAllowed(_)
        ));
        assert!(matches!(
            FetchError::from_code(403, String::new()),
            FetchError::Denied(_)
        ));
        assert!(matches!(
            FetchError::from_code(404, String::new()),
            FetchError::NotFound(_)
        ));
        let unknown: WireEvent =
            serde_json::from_str(r#"{"type":"WHATEVER","object":{}}"#).unwrap();
        assert_eq!(unknown.ty, EventType::Unknown);
    }
}

#[cfg(test)]
mod namespace_columns_tests {
    use super::*;

    #[test]
    fn live_namespace_columns_have_distinct_keys_and_null_wire_cells() {
        let defs: Vec<WireColumn> = serde_json::from_value(serde_json::json!([
            {"name": "Name", "type": "string", "format": "name"},
            {"name": "Status", "type": "string"},
            {"name": "CPU", "type": "number"},
        ]))
        .unwrap();
        let live = Layout::from_table(&defs, false, None, true, false, None);
        let once = Layout::from_table(&defs, false, None, false, false, None);
        assert_eq!(live.columns.len(), once.columns.len() + 4);
        assert_eq!(live.columns[2].key(), "server:CPU");
        assert_eq!(live.columns[5].key(), "flint:namespace-cpu");
        assert_eq!(live.columns[6].key(), "flint:namespace-memory");
        let cells = live.cells(
            vec!["ns".into(), "Active".into(), 5.into()],
            None,
            None,
            &mut Interner::default(),
            0,
        );
        assert!(cells[3..].iter().all(|cell| *cell == Cell::Null));

        let fallback = Layout::fallback(false, true);
        let cells = fallback.cells(Vec::new(), None, None, &mut Interner::default(), 0);
        assert_eq!(
            cells.as_ref(),
            [
                Cell::Name,
                Cell::Age,
                Cell::Null,
                Cell::Null,
                Cell::Null,
                Cell::Null
            ]
        );
    }
}
