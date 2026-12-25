//! CPU and memory columns for the pod and node lists, from the cluster feed's metrics poll. A
//! list makes no request of its own.
//!
//! The columns are appended to the snapshot's definitions and rows hold no cell for them. Their
//! values live in [`UsageValues`], the raw amounts of each row, built off the UI thread with the
//! rows they belong to. A value the poll did not report is [`MISSING_TEXT`], never zero, and
//! sorts last in both directions.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use flint_core::metrics::{Cpu, Memory, PodSample, Usage};
use flint_core::settings::SavedColumnWidths;
use flint_core::telemetry::{
    ClusterCapacity, ClusterTelemetry, PodIndex, PodKey, SideNeed, UsageRead,
};
use flint_core::thresholds::{ThresholdMetric, Thresholds};
use flint_core::{
    Column, ColumnRole, ColumnType, KindId, KindSnapshot, MetricsError, Row, SafeErrorText,
};

use super::list_usage_bar::{self, Bar, NODE_LABELS, POD_LABELS, Scale};
use super::list_usage_workloads::{OwnerChain, Reporting, Totals, WorkloadTotals};
use super::menu_fit::shorten;

/// Detail lines retain their explicit label for an unreported value.
pub(in crate::ui) const UNKNOWN_TEXT: &str = "unknown";
pub(in crate::ui) const MISSING_TEXT: &str = "—";

fn missing_reason(snapshot: &KindSnapshot, row: usize) -> &'static str {
    if snapshot.kind.as_str() == "pods"
        && let Some(row) = snapshot.rows.get(row)
    {
        for (column, cell) in snapshot.columns.iter().zip(&row.cells) {
            if !column.name.eq_ignore_ascii_case("status")
                && !column.name.eq_ignore_ascii_case("phase")
            {
                continue;
            }
            if let flint_core::Cell::Text(status) = cell {
                match status.trim() {
                    "Pending" | "ContainerCreating" => return NOT_RUNNING_YET,
                    "Completed" | "Succeeded" | "Failed" => return FINISHED,
                    _ => {}
                }
            }
        }
    }
    NOT_REPORTED
}

/// Why a reading is missing, as a list's cell and the detail pane say it.
pub(in crate::ui) const NOT_RUNNING_YET: &str = "Pod is not running yet.";
pub(in crate::ui) const FINISHED: &str = "Pod has finished.";
pub(in crate::ui) const NOT_REPORTED: &str = "Metrics not reported.";

/// What a pod or node list says when the cluster has no metrics-server.
pub(in crate::ui) const NOT_INSTALLED_HINT: &str = "CPU and memory columns need metrics-server, \
     which this cluster does not have. The cluster overview shows how to install it.";

/// What a pod or node list says when nothing polls the cluster's metrics.
pub(in crate::ui) const NO_FEED_HINT: &str = "CPU and memory columns appear while the cluster \
     overview is open or the cluster is watched in the background.";

/// The least room for a value, in characters, so that ordinary readings such as `250m` move no
/// column as they come and go.
const USAGE_MIN_CHARS: usize = 4;

/// Room, in characters, for the bar before the value.
pub(in crate::ui) const BAR_CHARS: usize = 7;

/// Room, in characters, kept before every value for the Over marker, so that it never moves the
/// bar.
pub(in crate::ui) const MARKER_CHARS: usize = 1;

/// What the CPU and Memory columns have to hold, over every row they show.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::ui) struct UsageWidths {
    /// The characters of the widest known value.
    widest: [usize; 2],
    /// Whether some row has a bar: `None` when no reading could say. Without one no room is kept
    /// for bars and their marker.
    bars: [Option<bool>; 2],
}

impl UsageWidths {
    fn at(role: ColumnRole) -> usize {
        usize::from(role == ColumnRole::MemoryUsage)
    }

    #[cfg(test)]
    pub(in crate::ui) fn for_tests(widest: [usize; 2], bars: bool) -> Self {
        Self {
            widest,
            bars: [Some(bars); 2],
        }
    }

    pub(in crate::ui) fn has_bars(&self, role: ColumnRole) -> bool {
        self.bars[Self::at(role)] == Some(true)
    }

    /// The width, in characters, of a usage column's values: its widest value and, beside bars,
    /// the marker's room. The bar sits directly before it.
    pub(in crate::ui) fn slot_chars(&self, role: ColumnRole) -> usize {
        let marker = if self.has_bars(role) { MARKER_CHARS } else { 0 };
        self.widest[Self::at(role)].max(USAGE_MIN_CHARS) + marker
    }

    /// The width, in characters, of the usage column `column`: its header, or its values with
    /// their bars.
    pub(in crate::ui) fn column_chars(&self, column: &Column) -> usize {
        let bar = if self.has_bars(column.role) {
            BAR_CHARS
        } else {
            0
        };
        (self.slot_chars(column.role) + bar).max(column.name.chars().count() + 2)
    }

    /// These widths, read after `before`: what this reading could not say stays as it was, so a
    /// failed read moves no column.
    pub(in crate::ui) fn after(mut self, before: Self) -> Self {
        for i in 0..2 {
            self.bars[i] = self.bars[i].or(before.bars[i]);
            if self.widest[i] == 0 {
                self.widest[i] = before.widest[i];
            }
        }
        self
    }

    /// Room for both, for a list over several clusters.
    pub(in crate::ui) fn merge(&mut self, other: Self) {
        for i in 0..2 {
            self.widest[i] = self.widest[i].max(other.widest[i]);
            self.bars[i] = match (self.bars[i], other.bars[i]) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (one, other) => one.or(other),
            };
        }
    }
}

const MIB: u64 = 1024 * 1024;

/// CPU in the list cells, as `kubectl top` prints it, with any non-zero use at least `1m`.
pub(in crate::ui) fn cpu_text(cpu: Cpu) -> String {
    format!("{}m", cpu.millis())
}

/// Memory in MiB, with any non-zero use at least `1Mi`.
pub(in crate::ui) fn memory_text(memory: Memory) -> String {
    format!("{}Mi", memory.bytes().div_ceil(MIB))
}

/// `nanos` of CPU in millicores, or cores from one core up. The one formatter for amounts shown
/// outside the list cells (detail rings, tooltips, the cluster overview).
pub(in crate::ui) fn cpu_amount(nanos: u64) -> String {
    let millis = nanos / 1_000_000;
    if millis < 1000 {
        format!("{millis}m")
    } else {
        format!("{:.2} cores", nanos as f64 / 1e9)
    }
}

/// `bytes` in binary units. The memory counterpart of [`cpu_amount`].
pub(in crate::ui) fn memory_amount(bytes: u64) -> String {
    const KIB: f64 = 1024.;
    let value = bytes as f64;
    if value < KIB * KIB {
        format!("{:.0} KiB", value / KIB)
    } else if value < KIB * KIB * KIB {
        format!("{:.0} MiB", value / (KIB * KIB))
    } else {
        format!("{:.1} GiB", value / (KIB * KIB * KIB))
    }
}

/// The kinds with usage columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum UsageSubject {
    Pods,
    Nodes,
    /// A workload kind: its use is the total over its current pods.
    Workloads(OwnerChain),
}

impl UsageSubject {
    /// The read the feed polls only while someone shows it. Node usage is always read.
    pub(in crate::ui) fn need(&self) -> Option<SideNeed> {
        match self {
            Self::Pods | Self::Workloads(_) => Some(SideNeed::PodUsage),
            Self::Nodes => None,
        }
    }

    pub(in crate::ui) fn of(kind: &KindId) -> Option<Self> {
        if *kind == KindId::pods() {
            return Some(Self::Pods);
        }
        if *kind == KindId::new("", "nodes") {
            return Some(Self::Nodes);
        }
        // A ReplicaSet's, Job's, StatefulSet's or DaemonSet's pods name it as their controller. A
        // Deployment's and a CronJob's are found through the ReplicaSets and Jobs they control.
        let chain = match (kind.group(), kind.plural()) {
            ("apps", "replicasets" | "statefulsets" | "daemonsets") | ("batch", "jobs") => {
                OwnerChain::Direct
            }
            ("apps", "deployments") => OwnerChain::ViaReplicaSets,
            ("batch", "cronjobs") => OwnerChain::ViaJobs,
            _ => return None,
        };
        Some(Self::Workloads(chain))
    }
}

/// Owned by the visible pane, independently of its long-lived telemetry subscription.
#[derive(Default)]
pub(in crate::ui) struct UsageInterest(Option<flint_core::telemetry::SideInterest>);

impl UsageInterest {
    pub(in crate::ui) fn show(
        &mut self,
        core: &flint_core::CoreHandle,
        cluster: &str,
        subject: Option<UsageSubject>,
    ) {
        if let Some(need) = subject.as_ref().and_then(UsageSubject::need) {
            self.0
                .get_or_insert_with(|| core.want_side_reads(cluster, need));
        } else {
            self.clear();
        }
    }

    pub(in crate::ui) fn clear(&mut self) {
        self.0 = None;
    }

    pub(in crate::ui) fn held(&self) -> bool {
        self.0.is_some()
    }
}

/// The most of a cluster's error a sentence about several clusters quotes. Its cells say it all.
const MAX_ERROR_CHARS: usize = 80;

/// Why the metrics API, though the cluster serves it, gives no current values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) enum MetricsGap {
    Forbidden,
    Failed(SafeErrorText),
    /// More entries than a feed holds.
    TooLarge,
    /// The feed ended: its last values are no longer current.
    Stopped,
}

impl MetricsGap {
    /// What the list and its CPU and Memory cells say on one cluster.
    pub(in crate::ui) fn text(&self) -> Cow<'static, str> {
        match self {
            Self::Forbidden => {
                "CPU and memory are unknown: your access does not allow reading metrics on this \
                 cluster."
                    .into()
            }
            Self::Failed(error) => {
                format!("CPU and memory are unknown: the last metrics read failed: {error}").into()
            }
            Self::TooLarge => {
                "CPU and memory are unknown: this cluster reports more metrics than Flint reads."
                    .into()
            }
            Self::Stopped => {
                "CPU and memory are unknown: Flint stopped reading this cluster's metrics.".into()
            }
        }
    }

    /// The same for a list over several clusters, which `names` are those it is true of.
    pub(in crate::ui) fn members_text(&self, names: &str) -> String {
        match self {
            Self::Forbidden => format!("No permission to read metrics on {names}."),
            Self::Failed(error) => {
                let error = shorten(&error.to_string(), MAX_ERROR_CHARS);
                let error = error.trim_end_matches('.');
                format!("The last metrics read failed on {names}: {error}.")
            }
            Self::TooLarge => format!("More metrics than Flint reads on {names}."),
            Self::Stopped => format!("Flint stopped reading metrics on {names}."),
        }
    }
}

/// What the cluster's metrics poll says for one kind.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::ui) enum UsageSource {
    /// The feed's first poll has not finished: no columns yet, and nothing to explain.
    #[default]
    Hidden,
    /// No feed runs for the cluster: no columns, and a hint that says when they appear.
    NoFeed,
    /// The cluster does not serve the metrics API: no columns, and a hint.
    NotInstalled,
    /// Read, but not whose use it is: the columns stay, every value unknown.
    Unknown,
    /// The API exists but gives no current values: the columns stay, every value unknown.
    Unread(MetricsGap),
    /// Pods' use, and what each requests and is limited to while the feed can say.
    Pods(Arc<BTreeMap<PodKey, PodSample>>, Option<PodIndex>),
    /// Nodes' use, and what each offers and its pods request while the feed can say.
    Nodes(Arc<BTreeMap<String, Usage>>, Option<ClusterCapacity>),
    /// Pods' use, which pod belongs to which workload, and what each workload's pods add up to.
    Workloads(
        Arc<BTreeMap<PodKey, PodSample>>,
        PodIndex,
        OwnerChain,
        WorkloadTotals,
    ),
}

impl UsageSource {
    /// The source `telemetry` gives. A workload kind's totals are added up here, which walks
    /// every pod: run it off the UI thread.
    #[cfg(test)]
    pub(in crate::ui) fn of(subject: UsageSubject, telemetry: Option<&ClusterTelemetry>) -> Self {
        Self::after(subject, telemetry, None)
    }

    /// `Self::of`, reusing the totals of `previous` when it holds the same readings and pods:
    /// an update to something else adds nothing up again.
    pub(in crate::ui) fn after(
        subject: UsageSubject,
        telemetry: Option<&ClusterTelemetry>,
        previous: Option<&Self>,
    ) -> Self {
        Self::reading(subject, telemetry, |usage, index, chain| {
            Self::workloads_after(usage, index, chain, previous)
        })
    }

    /// Whether this is what `telemetry` gives: nothing is added up to find out.
    pub(in crate::ui) fn is_of(
        &self,
        subject: UsageSubject,
        telemetry: Option<&ClusterTelemetry>,
    ) -> bool {
        // Totals follow from what they are of, and compare as equal.
        let now = Self::reading(subject, telemetry, |usage, index, chain| {
            Self::Workloads(usage, index, chain, WorkloadTotals::default())
        });
        *self == now
    }

    fn reading(
        subject: UsageSubject,
        telemetry: Option<&ClusterTelemetry>,
        workloads: impl FnOnce(Arc<BTreeMap<PodKey, PodSample>>, PodIndex, OwnerChain) -> Self,
    ) -> Self {
        let Some(telemetry) = telemetry else {
            return Self::NoFeed;
        };
        // The poll reports its own failures. Only a stopped feed's values are no longer current.
        let current = !telemetry.stopped;
        match subject {
            UsageSubject::Pods => {
                let index = telemetry.snapshot.pods.clone();
                Self::from_read(&telemetry.reads.pod_usage, current, |usage| {
                    Self::Pods(usage, index)
                })
            }
            UsageSubject::Workloads(chain) => {
                let index = telemetry.snapshot.pods.clone();
                Self::from_read(&telemetry.reads.pod_usage, current, |usage| match index {
                    Some(index) if chain.is_known(&index) => workloads(usage, index, chain),
                    // Without the pods, or the ReplicaSets or Jobs that say whose they are, a
                    // workload with no pod found is not a workload with none.
                    _ => Self::Unknown,
                })
            }
            UsageSubject::Nodes => {
                let capacity = telemetry.snapshot.capacity.clone();
                Self::from_read(&telemetry.reads.node_usage, current, |usage| {
                    Self::Nodes(usage, capacity)
                })
            }
        }
    }

    /// Pods' use over the workloads they belong to, with the totals worked out.
    #[cfg(test)]
    pub(in crate::ui) fn workloads(
        usage: Arc<BTreeMap<PodKey, PodSample>>,
        index: PodIndex,
        chain: OwnerChain,
    ) -> Self {
        Self::workloads_after(usage, index, chain, None)
    }

    fn workloads_after(
        usage: Arc<BTreeMap<PodKey, PodSample>>,
        index: PodIndex,
        chain: OwnerChain,
        previous: Option<&Self>,
    ) -> Self {
        let kept = match previous {
            Some(Self::Workloads(old_usage, old_index, old_chain, totals))
                if Arc::ptr_eq(old_usage, &usage) && *old_index == index && *old_chain == chain =>
            {
                Some(totals.clone())
            }
            _ => None,
        };
        let totals = kept.unwrap_or_else(|| WorkloadTotals::of(&index, &usage, chain));
        Self::Workloads(usage, index, chain, totals)
    }

    /// The totals of the workload with this `uid`, as the source holds them: no walk over pods.
    /// `None` if no pod of it is running and reporting, or the source holds no workloads.
    pub(in crate::ui) fn workload_totals(&self, uid: &str) -> Option<Totals> {
        match self {
            Self::Workloads(.., totals) => totals.get(uid),
            _ => None,
        }
    }

    /// How many unfinished pods the workload with this `uid` has when none of them reports.
    pub(in crate::ui) fn silent_pods(&self, uid: &str) -> usize {
        match self {
            Self::Workloads(.., totals) => totals.silent_pods(uid),
            _ => 0,
        }
    }

    fn from_read<K, V>(
        read: &UsageRead<K, V>,
        current: bool,
        known: impl FnOnce(Arc<BTreeMap<K, V>>) -> Self,
    ) -> Self {
        match read {
            UsageRead::Waiting => Self::Hidden,
            UsageRead::Unavailable(MetricsError::NotInstalled) => Self::NotInstalled,
            UsageRead::Current(values) if current => known(Arc::clone(values)),
            UsageRead::Current(_) => Self::Unread(MetricsGap::Stopped),
            UsageRead::TooLarge => Self::Unread(MetricsGap::TooLarge),
            UsageRead::Unavailable(MetricsError::Forbidden(_)) => {
                Self::Unread(MetricsGap::Forbidden)
            }
            UsageRead::Unavailable(MetricsError::Failed(error)) => {
                Self::Unread(MetricsGap::Failed(error.clone()))
            }
        }
    }

    pub(in crate::ui) fn shows_columns(&self) -> bool {
        !matches!(self, Self::Hidden | Self::NoFeed | Self::NotInstalled)
    }

    pub(in crate::ui) fn has_readings(&self) -> bool {
        matches!(self, Self::Pods(..) | Self::Nodes(..) | Self::Workloads(..))
    }

    /// Why the columns are missing, when that needs saying.
    pub(in crate::ui) fn hint(&self) -> Option<&'static str> {
        match self {
            Self::NoFeed => Some(NO_FEED_HINT),
            Self::NotInstalled => Some(NOT_INSTALLED_HINT),
            Self::Hidden
            | Self::Unknown
            | Self::Unread(_)
            | Self::Pods(..)
            | Self::Nodes(..)
            | Self::Workloads(..) => None,
        }
    }

    /// Why the columns show but hold no value.
    pub(in crate::ui) fn gap(&self) -> Option<&MetricsGap> {
        match self {
            Self::Unread(gap) => Some(gap),
            _ => None,
        }
    }

    /// Usage of each of `rows`, in their order. Reuses one key, so a row allocates nothing.
    pub(in crate::ui) fn values(&self, rows: &[Arc<Row>]) -> UsageValues {
        match self {
            Self::Hidden | Self::NoFeed | Self::NotInstalled => UsageValues::default(),
            Self::Unknown | Self::Unread(_) => {
                UsageValues::collect(rows.iter().map(|_| RowUsage::unknown()), false)
            }
            Self::Nodes(usage, capacity) => UsageValues::collect(
                rows.iter().map(|row| {
                    let Some(&used) = usage.get(&*row.name) else {
                        return RowUsage::unknown();
                    };
                    let Some(node) = capacity.as_ref().and_then(|c| c.node(&row.name)) else {
                        return RowUsage::budget_unknown(used);
                    };
                    // Without allocatable there is nothing to scale to: what pods request is a
                    // tick on that bar, not a bar of its own.
                    let scale = |requested: Option<u64>, allocatable: Option<u64>| {
                        allocatable
                            .map_or_else(Scale::default, |end| Scale::new(requested, Some(end)))
                    };
                    RowUsage::measured(
                        used,
                        scale(
                            node.requests.cpu.map(Cpu::nanos),
                            node.allocatable.cpu.map(Cpu::nanos),
                        ),
                        scale(
                            node.requests.memory.map(Memory::bytes),
                            node.allocatable.memory.map(Memory::bytes),
                        ),
                    )
                }),
                true,
            ),
            Self::Workloads(.., totals) => {
                UsageValues::collect(
                    rows.iter().map(|row| match totals.get(&row.uid) {
                        // No pod is running or reporting: nothing to show, which is not unknown.
                        None => RowUsage::idle().reported_by(Reporting {
                            pods: 0,
                            of: totals.silent_pods(&row.uid),
                        }),
                        Some(totals) if !totals.budgeted => {
                            RowUsage::budget_unknown(totals.usage()).reported_by(totals.reporting())
                        }
                        Some(totals) => RowUsage::measured(
                            totals.usage(),
                            Scale::new(totals.cpu.request, totals.cpu.limit),
                            Scale::new(totals.memory.request, totals.memory.limit),
                        )
                        .reported_by(totals.reporting()),
                    }),
                    false,
                )
            }
            Self::Pods(usage, index) => {
                let mut key = PodKey::default();
                UsageValues::collect(
                    rows.iter().map(|row| {
                        let mut find = || {
                            key.0.clear();
                            key.0.push_str(row.namespace.as_deref()?);
                            key.1.clear();
                            key.1.push_str(&row.name);
                            usage
                                .get(&key)
                                .filter(|sample| sample.follows_creation(row.created))
                        };
                        let Some(sample) = find() else {
                            return RowUsage::unknown();
                        };
                        // The budget only fits a sample of the containers it was read for.
                        let budget = index
                            .as_ref()
                            .and_then(|index| index.get(&row.uid))
                            .and_then(|pod| pod.budget.for_sample(sample));
                        let Some(budget) = budget else {
                            return RowUsage::budget_unknown(sample.usage);
                        };
                        RowUsage::measured(
                            sample.usage,
                            Scale::new(
                                budget.requests.cpu.map(Cpu::nanos),
                                budget.limits.cpu.map(Cpu::nanos),
                            ),
                            Scale::new(
                                budget.requests.memory.map(Memory::bytes),
                                budget.limits.memory.map(Memory::bytes),
                            ),
                        )
                    }),
                    false,
                )
            }
        }
    }
}

/// What a row's reading is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Reading {
    /// The poll did not report the row. Its amounts are meaningless.
    #[default]
    Unknown,
    /// A workload with no pod that is running and reporting: no value, and not a failed reading.
    Idle,
    /// Reported, and compared with what the row's scales say.
    Measured,
    /// Reported, but what to compare it with is not known: the feed has no record of the pod, or
    /// the sample covers other containers than the record's budget.
    BudgetUnknown,
}

/// One row's reading and what it is compared with.
#[derive(Debug, Clone, Copy)]
struct RowUsage {
    reading: Reading,
    usage: Usage,
    cpu: Scale,
    memory: Scale,
    /// For a workload: how many of its pods the reading covers.
    reporting: Option<Reporting>,
}

impl RowUsage {
    fn reported_by(self, reporting: Reporting) -> Self {
        Self {
            reporting: Some(reporting),
            ..self
        }
    }

    fn unknown() -> Self {
        Self {
            reading: Reading::Unknown,
            usage: Usage::default(),
            cpu: Scale::default(),
            memory: Scale::default(),
            reporting: None,
        }
    }

    fn idle() -> Self {
        Self {
            reading: Reading::Idle,
            ..Self::unknown()
        }
    }

    fn budget_unknown(usage: Usage) -> Self {
        Self {
            reading: Reading::BudgetUnknown,
            usage,
            ..Self::unknown()
        }
    }

    fn measured(usage: Usage, cpu: Scale, memory: Scale) -> Self {
        Self {
            reading: Reading::Measured,
            usage,
            cpu,
            memory,
            reporting: None,
        }
    }
}

/// Each row's raw CPU in nanocores and memory in bytes, by index into the snapshot's rows.
/// Rounded only for display, so that close values still sort apart.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::ui) struct UsageValues {
    /// Whether the poll reported the row. Its amounts are meaningless otherwise.
    known: Box<[Reading]>,
    cpu: Box<[u64]>,
    memory: Box<[u64]>,
    /// What each row's CPU and memory are compared with.
    cpu_scale: Box<[Scale]>,
    memory_scale: Box<[Scale]>,
    /// "2 of 5 pods reporting", for the rows whose reading leaves some of their pods out.
    partial: BTreeMap<usize, String>,
    /// The rows are nodes: the bar's wording differs.
    nodes: bool,
    /// What the columns have to hold, worked out once with the values so that drawing a cell
    /// does not scan the rows.
    widths: UsageWidths,
}

impl UsageValues {
    fn collect(rows: impl ExactSizeIterator<Item = RowUsage>, nodes: bool) -> Self {
        let len = rows.len();
        let (mut known, mut cpu, mut memory) = (
            Vec::with_capacity(len),
            Vec::with_capacity(len),
            Vec::with_capacity(len),
        );
        let (mut cpu_scale, mut memory_scale) = (Vec::with_capacity(len), Vec::with_capacity(len));
        let mut partial = BTreeMap::new();
        for (at, row) in rows.enumerate() {
            if let Some(text) = row.reporting.and_then(Reporting::text) {
                partial.insert(at, text);
            }
            known.push(row.reading);
            cpu.push(row.usage.cpu.nanos());
            memory.push(row.usage.memory.bytes());
            cpu_scale.push(row.cpu);
            memory_scale.push(row.memory);
        }
        let mut values = Self {
            known: known.into(),
            cpu: cpu.into(),
            memory: memory.into(),
            cpu_scale: cpu_scale.into(),
            memory_scale: memory_scale.into(),
            partial,
            nodes,
            widths: UsageWidths::default(),
        };
        let roles = [ColumnRole::CpuUsage, ColumnRole::MemoryUsage];
        values.widths.widest = roles.map(|role| {
            values.of_role(role).map_or(0, |(amounts, _)| {
                (0..amounts.len())
                    .filter_map(|row| values.known_value(amounts, row))
                    .max()
                    .map_or(0, |value| display(role, value).len())
            })
        });
        values.widths.bars = roles.map(|role| {
            // Whether a row has a bar does not depend on when it turns to a warning.
            let thresholds = Thresholds::default();
            let has = (0..len).any(|row| values.bar(role, row, &thresholds).is_some());
            // Only a reading of every row that has one, each compared with its budget, says
            // there is no bar: one that lacks some may lack the ones with bars.
            let unread =
                |reading: &Reading| matches!(reading, Reading::Unknown | Reading::BudgetUnknown);
            let judged =
                values.known.contains(&Reading::Measured) && !values.known.iter().any(unread);
            (has || judged).then_some(has)
        });
        values
    }

    fn of_role(&self, role: ColumnRole) -> Option<(&[u64], &[Scale])> {
        match role {
            ColumnRole::CpuUsage => Some((&self.cpu, &self.cpu_scale)),
            ColumnRole::MemoryUsage => Some((&self.memory, &self.memory_scale)),
            _ => None,
        }
    }

    /// `row`'s amount in `values`, if the poll reported the row.
    fn known_value(&self, values: &[u64], row: usize) -> Option<u64> {
        match self.known.get(row) {
            Some(Reading::Measured | Reading::BudgetUnknown) => values.get(row).copied(),
            _ => None,
        }
    }

    pub(in crate::ui) fn amount(&self, role: ColumnRole, row: usize) -> Option<u64> {
        self.known_value(self.of_role(role)?.0, row)
    }

    /// The text of `row`'s cell, if `role` is a usage column.
    pub(in crate::ui) fn text(&self, role: ColumnRole, row: usize) -> Option<String> {
        let (values, _) = self.of_role(role)?;
        Some(match self.known_value(values, row) {
            Some(value) => display(role, value),
            None => MISSING_TEXT.to_owned(),
        })
    }

    /// The bar of `row`'s cell, if it has a reading and something to compare it with.
    /// `thresholds` say when it turns to a warning.
    pub(in crate::ui) fn bar(
        &self,
        role: ColumnRole,
        row: usize,
        thresholds: &Thresholds,
    ) -> Option<Bar> {
        let (values, scales) = self.of_role(role)?;
        let used = self.known_value(values, row)?;
        list_usage_bar::bar(used, *scales.get(row)?, thresholds.get(usage_metric(role)?))
    }

    /// Explain missing readings using the same snapshot as the displayed row, and say which part
    /// of a workload's pods a reading covers.
    pub(in crate::ui) fn hover(
        &self,
        role: ColumnRole,
        row: usize,
        snapshot: &KindSnapshot,
    ) -> Option<String> {
        let text = self.reading_hover(role, row, snapshot)?;
        Some(match self.partial.get(&row) {
            Some(partial) => format!("{text}\n{partial}"),
            None => text,
        })
    }

    fn reading_hover(
        &self,
        role: ColumnRole,
        row: usize,
        snapshot: &KindSnapshot,
    ) -> Option<String> {
        let (values, scales) = self.of_role(role)?;
        match self.known.get(row) {
            Some(Reading::Idle) => {
                return Some("No pods are running and reporting metrics.".into());
            }
            Some(Reading::Unknown) | None => return Some(missing_reason(snapshot, row).into()),
            _ => {}
        }
        let used = self.known_value(values, row)?;
        if self.known.get(row) == Some(&Reading::BudgetUnknown) {
            return Some(list_usage_bar::hover_without_budget(used, |amount| {
                display(role, amount)
            }));
        }
        let labels = if self.nodes { NODE_LABELS } else { POD_LABELS };
        Some(list_usage_bar::hover(
            used,
            *scales.get(row)?,
            labels,
            |amount| display(role, amount),
        ))
    }

    pub(in crate::ui) fn widths(&self) -> UsageWidths {
        self.widths
    }

    /// Sort by the displayed raw quantity. Ties are stable and missing readings stay last in
    /// both directions. The share of the limit only draws the bars and their colour.
    pub(in crate::ui) fn sorted(
        &self,
        rows: &[u32],
        role: ColumnRole,
        descending: bool,
    ) -> Option<Arc<[u32]>> {
        let (values, _) = self.of_role(role)?;
        let value = |row: u32| self.known_value(values, row as usize);
        let mut sorted = rows.to_vec();
        sorted.sort_by(|&a, &b| match (value(a), value(b)) {
            (Some(a), Some(b)) if descending => b.cmp(&a),
            (Some(a), Some(b)) => a.cmp(&b),
            (a, b) => a.is_none().cmp(&b.is_none()),
        });
        Some(sorted.into())
    }
}

pub(in crate::ui) fn is_usage(role: ColumnRole) -> bool {
    usage_metric(role).is_some()
}

fn usage_metric(role: ColumnRole) -> Option<ThresholdMetric> {
    match role {
        ColumnRole::CpuUsage => Some(ThresholdMetric::CpuPercent),
        ColumnRole::MemoryUsage => Some(ThresholdMetric::MemoryPercent),
        _ => None,
    }
}

/// A raw amount as its column shows it.
fn display(role: ColumnRole, value: u64) -> String {
    match role {
        ColumnRole::CpuUsage => cpu_text(Cpu::from_nanos(value)),
        _ => memory_text(Memory::from_bytes(value)),
    }
}

/// Extends the server columns' measured `widths` to `columns`, with the usage columns' widths,
/// whose text rows do not hold.
pub(in crate::ui) fn fit_widths(widths: &mut Vec<usize>, columns: &[Column], usage: UsageWidths) {
    widths.resize(columns.len(), 0);
    for (width, column) in widths.iter_mut().zip(columns) {
        if is_usage(column.role) {
            *width = usage.column_chars(column);
        }
    }
}

/// One list's usage: where it comes from, and the values of the rows drawn.
#[derive(Debug, Default)]
pub(in crate::ui) struct ListUsage {
    source: UsageSource,
    /// The values of the snapshot drawn, replaced with it.
    values: Arc<UsageValues>,
    // A newer reading can arrive while a job runs. Its predecessor can still
    // be drawn, but must never become the cache entry for the new source.
    source_revision: u64,
    values_revision: Option<u64>,
    /// Moves whenever the readings stop being valid, so a job started before cannot land.
    generation: u64,
    /// The last server columns and the same with usage columns, so that snapshots share them.
    columns: Option<ColumnPair>,
    /// When a bar turns to a warning: the Settings thresholds in force for the cluster.
    thresholds: Thresholds,
    /// The columns were open before, so they show blank until the first poll answers rather
    /// than popping in (see [`ListUsage::reserving`]).
    reserved: bool,
    /// What the columns have to hold, by the last readings that could say.
    widths: UsageWidths,
    /// See [`ListUsage::note_drawn`].
    last_drawn: [usize; 2],
}

/// A kind's server columns, and the same with the usage columns.
type ColumnPair = (Arc<[Column]>, Arc<[Column]>);

impl ListUsage {
    /// A list whose first poll is pending. With `saved` (the widths it was saved with) holding
    /// both usage columns, they show blank from the first frame, until the poll says whether
    /// there are any. The saved keys are the signal: nothing else remembers it.
    pub(in crate::ui) fn reserving(kind: &KindId, saved: &SavedColumnWidths) -> Self {
        let has = |role| saved.contains_key(&Column::synthetic("", ColumnType::Number, role).key());
        ListUsage {
            reserved: UsageSubject::of(kind).is_some()
                && has(ColumnRole::CpuUsage)
                && has(ColumnRole::MemoryUsage),
            ..Default::default()
        }
    }

    /// Whether the usage columns are drawn: the poll has readings, or says the API exists, or
    /// has not answered and the columns were reserved.
    fn shows_columns(&self) -> bool {
        self.source.shows_columns() || (self.reserved && self.source == UsageSource::Hidden)
    }

    /// Takes the poll's newest state. `true` if it changes what the list shows.
    pub(in crate::ui) fn set_source(&mut self, source: UsageSource) -> bool {
        if self.source == source {
            return false;
        }
        // The first poll answered: a feed that restarts later does not reserve the columns again.
        if !matches!(source, UsageSource::Hidden | UsageSource::NoFeed) {
            self.reserved = false;
        }
        if !source.has_readings() {
            self.generation += 1;
            self.values = Arc::default();
        }
        if source == UsageSource::NotInstalled {
            self.widths = UsageWidths::default();
        }
        self.source_revision += 1;
        self.source = source;
        true
    }

    /// Takes the thresholds in force. `true` if they change what the list shows.
    pub(in crate::ui) fn set_thresholds(&mut self, thresholds: Thresholds) -> bool {
        std::mem::replace(&mut self.thresholds, thresholds) != thresholds
    }

    pub(in crate::ui) fn legend(&self, role: ColumnRole, kind: &KindId) -> Option<String> {
        let threshold = self.thresholds.get(usage_metric(role)?);
        Some(list_usage_bar::legend(
            threshold,
            matches!(UsageSubject::of(kind), Some(UsageSubject::Nodes)),
        ))
    }

    /// The bar of a usage column's cell for the row at `row` of the snapshot drawn.
    pub(in crate::ui) fn bar(&self, role: ColumnRole, row: usize) -> Option<Bar> {
        self.values.bar(role, row, &self.thresholds)
    }

    /// What the columns of the snapshot drawn have to hold.
    pub(in crate::ui) fn widths(&self) -> UsageWidths {
        self.widths
    }

    /// Notes how wide, in characters, the list drew the usage column `role`.
    pub(in crate::ui) fn note_drawn(&mut self, role: ColumnRole, chars: usize) {
        self.last_drawn[UsageWidths::at(role)] = chars;
    }

    /// How wide the usage column `column` is likely to be once its readings are back: as wide
    /// as it was last drawn. A guess below that would ask for readings whose columns then do
    /// not fit, again and again.
    pub(in crate::ui) fn expected_chars(&self, column: &Column) -> usize {
        self.widths()
            .column_chars(column)
            .max(self.last_drawn[UsageWidths::at(column.role)])
    }

    /// What hovering a usage column's cell says for the row at `row` of the snapshot drawn.
    pub(in crate::ui) fn hover(
        &self,
        role: ColumnRole,
        row: usize,
        snapshot: &KindSnapshot,
    ) -> Option<String> {
        if self.source == UsageSource::Hidden {
            return None;
        }
        if let Some(gap) = self.source.gap().filter(|_| is_usage(role)) {
            return Some(gap.text().into_owned());
        }
        self.values.hover(role, row, snapshot)
    }

    pub(in crate::ui) fn source(&self) -> &UsageSource {
        &self.source
    }

    pub(in crate::ui) fn generation(&self) -> u64 {
        self.generation
    }

    /// Why the columns are missing or hold no value, when that needs saying.
    pub(in crate::ui) fn hint(&self) -> Option<Cow<'static, str>> {
        self.source
            .hint()
            .map(Cow::Borrowed)
            .or_else(|| self.source.gap().map(MetricsGap::text))
    }

    /// Whether the columns are missing only because nothing polls the cluster. An ordinary
    /// state in On view mode, so the list says it in its toolbar and keeps its height.
    pub(in crate::ui) fn no_feed(&self) -> bool {
        self.source == UsageSource::NoFeed
    }

    pub(in crate::ui) fn source_revision(&self) -> u64 {
        self.source_revision
    }

    pub(in crate::ui) fn reuse(
        &self,
        shown: &Arc<KindSnapshot>,
        next: &Arc<KindSnapshot>,
    ) -> Option<Arc<UsageValues>> {
        (Arc::ptr_eq(shown, next) && self.values_revision == Some(self.source_revision))
            .then(|| self.values.clone())
    }

    pub(in crate::ui) fn set_values(&mut self, revision: u64, values: Arc<UsageValues>) {
        self.values_revision = Some(revision);
        self.widths = values.widths.after(self.widths);
        self.values = values;
    }

    /// The text of a usage column's cell for the row at `row` of the snapshot drawn.
    pub(in crate::ui) fn cell(&self, role: ColumnRole, row: usize) -> Option<String> {
        // Reserved columns stay blank until the first poll answers: nothing is unknown yet.
        if self.source == UsageSource::Hidden {
            return None;
        }
        self.values.text(role, row)
    }

    /// The columns to draw for `server`'s: with the usage columns while they show. Kept apart
    /// from the snapshot, so that a new snapshot copies no row references.
    pub(in crate::ui) fn columns_for(&mut self, server: &Arc<[Column]>) -> Arc<[Column]> {
        // Before the kind is listed there are no server columns, and usage columns alone would
        // be drawn as the whole table.
        if !self.shows_columns() || server.is_empty() {
            return Arc::clone(server);
        }
        self.with_usage(server)
    }

    pub(in crate::ui) fn with_usage(&mut self, server: &Arc<[Column]>) -> Arc<[Column]> {
        if let Some((known, with_usage)) = &self.columns
            && Arc::ptr_eq(known, server)
        {
            return Arc::clone(with_usage);
        }
        let with_usage: Arc<[Column]> = server
            .iter()
            .cloned()
            .chain(flint_core::table::usage_columns())
            .collect();
        self.columns = Some((Arc::clone(server), Arc::clone(&with_usage)));
        with_usage
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn amounts_outside_the_cells_switch_to_cores_and_gib() {
        assert_eq!(cpu_amount(250_000_000), "250m");
        assert_eq!(cpu_amount(4_000_000_000), "4.00 cores");
        assert_eq!(memory_amount(300 << 20), "300 MiB");
        assert_eq!(memory_amount(3 << 30), "3.0 GiB");
    }

    use super::*;
    use flint_core::metrics::{ContainerMetrics, PodMetrics};
    use flint_core::telemetry::Availability;

    fn usage(millis: u64, mib: u64) -> Usage {
        Usage {
            cpu: Cpu::from_nanos(millis * 1_000_000),
            memory: Memory::from_bytes(mib * MIB),
        }
    }

    /// When [`sample`]'s window ends; it lasts [`WINDOW_SECS`].
    const SAMPLED_AT: i64 = 1_000;
    const WINDOW_SECS: i64 = 15;

    fn row(namespace: Option<&str>, name: &str) -> Arc<Row> {
        created_row(namespace, name, Some(SAMPLED_AT - WINDOW_SECS))
    }

    fn created_row(namespace: Option<&str>, name: &str, created: Option<i64>) -> Arc<Row> {
        Arc::new(Row {
            uid: name.into(),
            name: name.into(),
            namespace: namespace.map(Into::into),
            resource_version: "1".into(),
            generation: None,
            controller_owner: None,
            created,
            labels: Box::new([]),
            cells: Box::new([]),
        })
    }

    fn sample(millis: u64, mib: u64) -> PodSample {
        PodMetrics {
            namespace: "ns".into(),
            name: "pod".into(),
            timestamp: Some(jiff::Timestamp::from_second(SAMPLED_AT).unwrap()),
            window: Some(jiff::SignedDuration::from_secs(WINDOW_SECS)),
            containers: vec![ContainerMetrics {
                name: "app".into(),
                usage: usage(millis, mib),
            }],
        }
        .sample()
    }

    fn one_pod(sample: PodSample) -> UsageSource {
        let key = ("a".to_owned(), "web".to_owned());
        UsageSource::Pods(Arc::new([(key, sample)].into_iter().collect()), None)
    }

    #[test]
    fn a_replaced_pod_shows_no_usage_of_the_old_one() {
        let source = one_pod(sample(5, 7));
        let replacement = [created_row(Some("a"), "web", Some(SAMPLED_AT + 1))];
        let values = source.values(&replacement);
        assert_eq!(values.text(ColumnRole::CpuUsage, 0).unwrap(), MISSING_TEXT);
        assert_eq!(
            values.text(ColumnRole::MemoryUsage, 0).unwrap(),
            MISSING_TEXT
        );
        // Created while the window was open: the reading may cover the pod before it.
        let during = [created_row(Some("a"), "web", Some(SAMPLED_AT - 1))];
        assert_eq!(
            source
                .values(&during)
                .text(ColumnRole::CpuUsage, 0)
                .unwrap(),
            MISSING_TEXT
        );
        let unproved = [created_row(Some("a"), "web", None)];
        assert_eq!(
            source
                .values(&unproved)
                .text(ColumnRole::CpuUsage, 0)
                .unwrap(),
            MISSING_TEXT
        );
        let same_pod = [created_row(
            Some("a"),
            "web",
            Some(SAMPLED_AT - WINDOW_SECS),
        )];
        assert_eq!(
            source
                .values(&same_pod)
                .text(ColumnRole::CpuUsage, 0)
                .unwrap(),
            "5m"
        );
    }

    #[test]
    fn forbidden_watches_do_not_hide_successful_metrics() {
        let key = ("a".to_owned(), "web".to_owned());
        let reads = flint_core::telemetry::SideReads {
            pod_usage: UsageRead::Current(Arc::new([(key, sample(5, 7))].into_iter().collect())),
            ..Default::default()
        };
        let source = |stopped| {
            let telemetry = ClusterTelemetry::for_tests(
                Availability::CannotBeChecked(None),
                reads.clone(),
                stopped,
            );
            UsageSource::of(UsageSubject::Pods, Some(&telemetry))
        };
        let values = source(false).values(&[row(Some("a"), "web")]);
        assert_eq!(values.text(ColumnRole::CpuUsage, 0).unwrap(), "5m");
        assert_eq!(source(true), UsageSource::Unread(MetricsGap::Stopped));
    }

    // #1454: each reason the metrics API gives no values reads differently, on the list and on a
    // cell, and the values stay unknown.
    #[test]
    fn each_reason_for_no_readings_is_said_on_the_list_and_its_cells() {
        let read = |pod_usage: UsageRead<PodKey, PodSample>, stopped| {
            let reads = flint_core::telemetry::SideReads {
                pod_usage,
                ..Default::default()
            };
            let telemetry = ClusterTelemetry::for_tests(Availability::Checked, reads, stopped);
            UsageSource::of(UsageSubject::Pods, Some(&telemetry))
        };
        let snapshot = KindSnapshot {
            kind: KindId::pods(),
            rows: vec![row(Some("a"), "web")],
            ..Default::default()
        };
        let mut said = std::collections::HashSet::new();
        for (source, words) in [
            (
                read(
                    UsageRead::Unavailable(MetricsError::Forbidden(SafeErrorText::reduced("no"))),
                    false,
                ),
                "access does not allow",
            ),
            (
                read(
                    UsageRead::Unavailable(MetricsError::Failed(SafeErrorText::reduced(
                        "timed out",
                    ))),
                    false,
                ),
                "timed out",
            ),
            (read(UsageRead::TooLarge, false), "more metrics than"),
            (
                read(UsageRead::Current(Arc::default()), true),
                "stopped reading",
            ),
        ] {
            assert!(source.shows_columns(), "{source:?}");
            let mut usage = ListUsage::default();
            usage.set_source(source);
            let values = usage.source().values(&snapshot.rows);
            assert_eq!(values.amount(ColumnRole::CpuUsage, 0), None);
            let hint = usage.hint().expect("the list says why").into_owned();
            assert!(hint.contains(words), "{hint}");
            assert_eq!(
                usage.hover(ColumnRole::CpuUsage, 0, &snapshot),
                Some(hint.clone())
            );
            said.insert(hint);
        }
        assert_eq!(said.len(), 4);
    }

    #[test]
    fn sorting_keeps_full_precision_and_huge_memory_displays_exactly() {
        let parsed = |cpu: &str, memory: &str| Usage {
            cpu: cpu.parse().unwrap(),
            memory: memory.parse().unwrap(),
        };
        let values = collect(&[
            Some(parsed("100100000n", "5Pi")),
            Some(parsed("100900000n", "6Pi")),
        ]);
        let down = values.sorted(&[0, 1], ColumnRole::CpuUsage, true).unwrap();
        assert_eq!(&*down, &[1, 0]);
        let down = values
            .sorted(&[0, 1], ColumnRole::MemoryUsage, true)
            .unwrap();
        assert_eq!(&*down, &[1, 0]);
        assert_eq!(
            values.text(ColumnRole::MemoryUsage, 0).unwrap(),
            "5368709120Mi"
        );
        assert_eq!(
            values.text(ColumnRole::MemoryUsage, 1).unwrap(),
            "6442450944Mi"
        );
    }

    fn collect(usage: &[Option<Usage>]) -> UsageValues {
        UsageValues::collect(
            usage.iter().map(|&usage| match usage {
                Some(usage) => RowUsage::measured(usage, Scale::default(), Scale::default()),
                None => RowUsage::unknown(),
            }),
            false,
        )
    }

    #[test]
    fn filter_jobs_reuse_only_the_same_snapshot_and_reading() {
        let mut usage = ListUsage::default();
        usage.set_source(nodes(&[("a", 1, 2)]));
        let snapshot = Arc::new(KindSnapshot::default());
        let revision = usage.source_revision();
        let values = Arc::new(usage.source().values(&snapshot.rows));
        usage.set_values(revision, values.clone());
        assert!(Arc::ptr_eq(
            &usage.reuse(&snapshot, &snapshot).unwrap(),
            &values
        ));
        assert!(
            usage
                .reuse(&snapshot, &Arc::new(KindSnapshot::default()))
                .is_none()
        );
        usage.set_source(nodes(&[("a", 2, 3)]));
        usage.set_values(revision, values);
        assert!(usage.reuse(&snapshot, &snapshot).is_none());
    }

    fn nodes(values: &[(&str, u64, u64)]) -> UsageSource {
        UsageSource::Nodes(
            Arc::new(
                values
                    .iter()
                    .map(|&(name, cpu, memory)| (name.to_owned(), usage(cpu, memory)))
                    .collect(),
            ),
            None,
        )
    }

    fn budgeted_pod(spec: serde_json::Value) -> PodIndex {
        use flint_core::telemetry::PodRecord;
        let spec = serde_json::from_value(spec).unwrap();
        let record = PodRecord {
            namespace: "a".into(),
            name: "web".into(),
            created: Some(SAMPLED_AT - WINDOW_SECS),
            budget: flint_core::metrics::PodBudgetCheck::of(&spec),
            node: None,
            owner: None,
            finished: false,
        };
        PodIndex::for_tests([("web", record)], Default::default())
    }

    fn web_row() -> Arc<Row> {
        let mut row = row(Some("a"), "web");
        Arc::get_mut(&mut row).unwrap().uid = "web".into();
        row
    }

    #[test]
    fn a_pod_bar_ends_at_its_limit_with_a_tick_at_its_request() {
        let index = budgeted_pod(serde_json::json!({"containers": [{
            "name": "app",
            "resources": {
                "requests": {"cpu": "10m", "memory": "100Mi"},
                "limits": {"cpu": "20m"}
            }
        }]}));
        let key = ("a".to_owned(), "web".to_owned());
        let source = UsageSource::Pods(
            Arc::new([(key, sample(10, 150))].into_iter().collect()),
            Some(index),
        );
        let values = source.values(&[web_row()]);
        let thresholds = Thresholds::default();
        let cpu = values.bar(ColumnRole::CpuUsage, 0, &thresholds).unwrap();
        assert_eq!((cpu.fill, cpu.tick), (0.5, Some(0.5)));
        assert_eq!(
            values
                .hover(ColumnRole::CpuUsage, 0, &KindSnapshot::default())
                .unwrap(),
            "Using 10m\nRequest: 10m (100% used)\nLimit: 20m (50% used)"
        );
        // A request and no limit: the bar ends at the request, and use past it is over.
        let memory = values.bar(ColumnRole::MemoryUsage, 0, &thresholds).unwrap();
        assert_eq!(memory.fill, 1.);
        assert_eq!(memory.level, list_usage_bar::BarLevel::Over);
        let hover = values
            .hover(ColumnRole::MemoryUsage, 0, &KindSnapshot::default())
            .unwrap();
        assert!(hover.contains("No limit"), "{hover}");
    }

    #[test]
    fn a_pod_with_no_budget_or_no_reading_has_no_bar() {
        let key = ("a".to_owned(), "web".to_owned());
        let unbudgeted = budgeted_pod(serde_json::json!({"containers": [{"name": "app"}]}));
        let thresholds = Thresholds::default();
        let source = |index| {
            UsageSource::Pods(
                Arc::new([(key.clone(), sample(10, 10))].into_iter().collect()),
                index,
            )
        };
        for index in [Some(unbudgeted), None] {
            let values = source(index).values(&[web_row()]);
            assert_eq!(values.text(ColumnRole::CpuUsage, 0).unwrap(), "10m");
            assert_eq!(values.bar(ColumnRole::CpuUsage, 0, &thresholds), None);
        }
        let missing = UsageSource::Unknown.values(&[web_row()]);
        assert_eq!(missing.bar(ColumnRole::CpuUsage, 0, &thresholds), None);
        assert_eq!(
            missing
                .hover(ColumnRole::CpuUsage, 0, &KindSnapshot::default())
                .as_deref(),
            Some("Metrics not reported.")
        );
    }

    #[test]
    fn a_node_bar_ends_at_allocatable_with_a_tick_at_what_pods_request() {
        use flint_core::telemetry::{Allocatable, NodeCapacity, Reserved};
        let capacity = ClusterCapacity {
            nodes: Arc::new([NodeCapacity {
                name: "n1".into(),
                allocatable: Allocatable {
                    cpu: Some(Cpu::from_nanos(4_000_000_000)),
                    memory: None,
                    pods: None,
                },
                requests: Reserved {
                    cpu: Some(Cpu::from_nanos(1_000_000_000)),
                    memory: None,
                },
                limits: Reserved::default(),
                pods: None,
            }]),
        };
        let source = UsageSource::Nodes(
            Arc::new([("n1".to_owned(), usage(2000, 5))].into_iter().collect()),
            Some(capacity),
        );
        let values = source.values(&[row(None, "n1")]);
        let cpu = values
            .bar(ColumnRole::CpuUsage, 0, &Thresholds::default())
            .unwrap();
        assert_eq!((cpu.fill, cpu.tick), (0.5, Some(0.25)));
        assert_eq!(
            values.bar(ColumnRole::MemoryUsage, 0, &Thresholds::default()),
            None
        );
        assert!(
            values
                .hover(ColumnRole::CpuUsage, 0, &KindSnapshot::default())
                .unwrap()
                .contains("Allocatable")
        );
    }

    #[test]
    fn usage_columns_sort_by_the_displayed_quantity_whatever_the_limits() {
        let mk =
            |cpu: u64, scale: Scale| RowUsage::measured(usage(cpu, 1), scale, Scale::default());
        let values = UsageValues::collect(
            [
                mk(500, Scale::default()),
                mk(20, Scale::new(None, Some(100_000_000))),
                mk(90, Scale::new(Some(100_000_000), None)),
                mk(100, Scale::default()),
            ]
            .into_iter(),
            false,
        );
        let order = [0, 1, 2, 3];
        let up = values.sorted(&order, ColumnRole::CpuUsage, false).unwrap();
        assert_eq!(&*up, &[1, 2, 3, 0]);
        let down = values.sorted(&order, ColumnRole::CpuUsage, true).unwrap();
        assert_eq!(&*down, &[0, 3, 2, 1]);
    }

    #[test]
    fn raw_usage_orders_pods_whatever_their_limits() {
        let no_budget = Scale::default();
        let limit = Scale::new(None, Some(100));
        let values = UsageValues::collect(
            [
                RowUsage::measured(usage(0, 0), limit, limit),
                RowUsage::measured(usage(500, 300), no_budget, no_budget),
                RowUsage::measured(usage(10, 400), no_budget, no_budget),
                RowUsage::unknown(),
            ]
            .into_iter(),
            false,
        );
        let rows = [0, 1, 2, 3];
        assert_eq!(
            &*values.sorted(&rows, ColumnRole::CpuUsage, true).unwrap(),
            &[1, 2, 0, 3]
        );
        assert_eq!(
            &*values.sorted(&rows, ColumnRole::MemoryUsage, true).unwrap(),
            &[2, 1, 0, 3]
        );
        assert_eq!(
            &*values.sorted(&rows, ColumnRole::CpuUsage, false).unwrap(),
            &[0, 2, 1, 3]
        );
    }

    #[test]
    fn thresholds_change_only_when_they_differ() {
        let mut usage = ListUsage::default();
        assert!(!usage.set_thresholds(Thresholds::default()));
        let mut custom = flint_core::thresholds::ThresholdOverrides::default();
        custom.set(ThresholdMetric::CpuPercent, Some(50)).unwrap();
        assert!(usage.set_thresholds(Thresholds::default().merged(&custom)));
    }

    #[test]
    fn pods_nodes_and_workloads_have_usage() {
        assert_eq!(UsageSubject::of(&KindId::pods()), Some(UsageSubject::Pods));
        assert_eq!(
            UsageSubject::of(&KindId::new("", "nodes")),
            Some(UsageSubject::Nodes)
        );
        let workload = |group: &str, plural: &str| UsageSubject::of(&KindId::new(group, plural));
        for (group, plural) in [
            ("apps", "replicasets"),
            ("apps", "statefulsets"),
            ("apps", "daemonsets"),
            ("batch", "jobs"),
        ] {
            assert_eq!(
                workload(group, plural),
                Some(UsageSubject::Workloads(OwnerChain::Direct))
            );
        }
        assert_eq!(
            workload("apps", "deployments"),
            Some(UsageSubject::Workloads(OwnerChain::ViaReplicaSets))
        );
        assert_eq!(
            workload("batch", "cronjobs"),
            Some(UsageSubject::Workloads(OwnerChain::ViaJobs))
        );
        assert_eq!(workload("", "services"), None);
        assert_eq!(workload("metrics.k8s.io", "pods"), None);
    }

    /// What the UI thread reads of thousands of pods' totals is held by the source: with the pods
    /// themselves gone, the rows and the detail pane still get the totals, so reading them walks
    /// no pod.
    #[test]
    fn workload_totals_of_thousands_of_pods_are_read_without_walking_them() {
        use flint_core::telemetry::{Controllers, PodOwner, PodRecord};
        const PODS: usize = 5_000;
        const WORKLOADS: usize = 50;
        let spec = serde_json::from_value(serde_json::json!({"containers": [{
            "name": "app",
            "resources": {"requests": {"cpu": "10m"}, "limits": {"cpu": "20m"}}
        }]}))
        .unwrap();
        let names: Vec<String> = (0..PODS).map(|n| format!("pod-{n}")).collect();
        let records = names.iter().enumerate().map(|(n, name)| {
            let record = PodRecord {
                namespace: "a".into(),
                name: name.as_str().into(),
                created: Some(SAMPLED_AT - WINDOW_SECS),
                budget: flint_core::metrics::PodBudgetCheck::of(&spec),
                node: None,
                owner: Some(PodOwner {
                    group: "apps".into(),
                    kind: "StatefulSet".into(),
                    name: "db".into(),
                    uid: format!("sts-{}", n % WORKLOADS).into(),
                }),
                finished: false,
            };
            (&*Box::leak(format!("uid-{n}").into_boxed_str()), record)
        });
        let index = PodIndex::for_tests(records, Controllers::new());
        let samples: Arc<BTreeMap<PodKey, PodSample>> = Arc::new(
            names
                .iter()
                .map(|name| (("a".to_owned(), name.clone()), sample(10, 10)))
                .collect(),
        );
        let source = UsageSource::workloads(samples.clone(), index, OwnerChain::Direct);
        let UsageSource::Workloads(_, _, _, totals) = source else {
            unreachable!()
        };
        // The same source, now without a single pod to walk.
        let source = UsageSource::Workloads(
            samples,
            PodIndex::for_tests([], Controllers::new()),
            OwnerChain::Direct,
            totals,
        );

        let per_workload = PODS / WORKLOADS;
        let total = source.workload_totals("sts-7").unwrap();
        assert_eq!(total.pods, per_workload);
        assert_eq!(total.cpu.used, per_workload as u64 * 10_000_000);
        assert_eq!(total.cpu.limit, Some(per_workload as u64 * 20_000_000));
        assert_eq!(source.workload_totals("none"), None);

        let rows: Vec<_> = (0..WORKLOADS)
            .map(|n| {
                let mut row = row(Some("a"), "w");
                Arc::get_mut(&mut row).unwrap().uid = format!("sts-{n}").into();
                row
            })
            .collect();
        let values = source.values(&rows);
        let shown = format!("{}m", per_workload * 10);
        assert!((0..WORKLOADS).all(|n| values.text(ColumnRole::CpuUsage, n).unwrap() == shown));
    }

    // covers #1455: a workload's cell says when it covers only some of the workload's pods.
    #[test]
    fn a_workload_cell_says_how_many_of_its_pods_report() {
        let hover = |reading: RowUsage| {
            UsageValues::collect([reading].into_iter(), false)
                .hover(ColumnRole::CpuUsage, 0, &KindSnapshot::default())
                .unwrap()
        };
        let read = RowUsage::measured(usage(250, 15), Scale::default(), Scale::default());
        let some = hover(read.reported_by(Reporting { pods: 2, of: 5 }));
        assert!(some.ends_with("\n2 of 5 pods reporting"), "{some}");
        let all = hover(read.reported_by(Reporting { pods: 5, of: 5 }));
        assert!(!all.contains("reporting"), "{all}");
        assert_eq!(
            hover(RowUsage::idle().reported_by(Reporting { pods: 0, of: 3 })),
            "No pods are running and reporting metrics.\n0 of 3 pods reporting"
        );
    }

    #[test]
    fn a_workload_with_no_reporting_pod_shows_no_value_and_sorts_after_the_others() {
        use flint_core::telemetry::{Controllers, PodOwner, PodRecord};
        let owner = PodOwner {
            group: "apps".into(),
            kind: "StatefulSet".into(),
            name: "db".into(),
            uid: "sts".into(),
        };
        let spec = serde_json::from_value(serde_json::json!({"containers": [{
            "name": "app",
            "resources": {"requests": {"cpu": "10m"}, "limits": {"cpu": "20m"}}
        }]}))
        .unwrap();
        let record = PodRecord {
            namespace: "a".into(),
            name: "web".into(),
            created: Some(SAMPLED_AT - WINDOW_SECS),
            budget: flint_core::metrics::PodBudgetCheck::of(&spec),
            node: None,
            owner: Some(owner),
            finished: false,
        };
        let index = PodIndex::for_tests([("web", record)], Controllers::new());
        let key = ("a".to_owned(), "web".to_owned());
        let source = UsageSource::workloads(
            Arc::new([(key, sample(10, 10))].into_iter().collect()),
            index,
            OwnerChain::ViaReplicaSets,
        );
        let uid_row = |uid: &str| {
            let mut row = row(Some("a"), uid);
            Arc::get_mut(&mut row).unwrap().uid = uid.into();
            row
        };
        let rows = [uid_row("empty"), uid_row("sts")];
        let values = source.values(&rows);
        assert_eq!(values.text(ColumnRole::CpuUsage, 0).unwrap(), "—");
        assert_eq!(
            values
                .hover(ColumnRole::CpuUsage, 0, &KindSnapshot::default())
                .as_deref(),
            Some("No pods are running and reporting metrics.")
        );
        assert_eq!(values.text(ColumnRole::CpuUsage, 1).unwrap(), "10m");
        let thresholds = Thresholds::default();
        assert_eq!(values.bar(ColumnRole::CpuUsage, 0, &thresholds), None);
        let bar = values.bar(ColumnRole::CpuUsage, 1, &thresholds).unwrap();
        assert_eq!((bar.fill, bar.tick), (0.5, Some(0.5)));
        let order = [0, 1];
        let up = values.sorted(&order, ColumnRole::CpuUsage, false).unwrap();
        assert_eq!(&*up, &[1, 0]);
        let down = values.sorted(&order, ColumnRole::CpuUsage, true).unwrap();
        assert_eq!(&*down, &[1, 0]);
    }

    #[test]
    fn missing_metrics_explain_the_pod_status_for_both_columns() {
        for (column, status, reason) in [
            ("Status", "Pending", "Pod is not running yet."),
            ("Status", "ContainerCreating", "Pod is not running yet."),
            ("Status", "Completed", "Pod has finished."),
            ("Phase", "Succeeded", "Pod has finished."),
            ("Phase", "Failed", "Pod has finished."),
            ("Status", "Running", "Metrics not reported."),
        ] {
            let mut pod = web_row();
            Arc::make_mut(&mut pod).cells = vec![flint_core::Cell::Text(status.into())].into();
            let snapshot = KindSnapshot {
                kind: KindId::pods(),
                columns: vec![Column::synthetic(
                    column,
                    ColumnType::String,
                    ColumnRole::Value,
                )]
                .into(),
                rows: vec![pod],
                ..Default::default()
            };
            let values = UsageSource::Unknown.values(&snapshot.rows);
            for role in [ColumnRole::CpuUsage, ColumnRole::MemoryUsage] {
                assert_eq!(values.text(role, 0).unwrap(), "—");
                assert_eq!(values.hover(role, 0, &snapshot).as_deref(), Some(reason));
            }
        }
    }

    #[test]
    fn a_missing_value_is_unknown_and_a_measured_zero_is_zero() {
        let rows = [row(None, "idle"), row(None, "missing")];
        let values = nodes(&[("idle", 0, 0)]).values(&rows);
        assert_eq!(values.text(ColumnRole::CpuUsage, 0).unwrap(), "0m");
        assert_eq!(values.text(ColumnRole::MemoryUsage, 0).unwrap(), "0Mi");
        assert_eq!(values.text(ColumnRole::CpuUsage, 1).unwrap(), MISSING_TEXT);
        assert_eq!(
            values.text(ColumnRole::MemoryUsage, 1).unwrap(),
            MISSING_TEXT
        );
        assert_eq!(values.text(ColumnRole::CpuUsage, 9).unwrap(), MISSING_TEXT);
        assert_eq!(values.text(ColumnRole::Value, 0), None);
    }

    #[test]
    fn a_failed_poll_leaves_every_value_unknown() {
        let values = UsageSource::Unknown.values(&[row(None, "a")]);
        assert_eq!(values.text(ColumnRole::CpuUsage, 0).unwrap(), MISSING_TEXT);
    }

    #[test]
    fn pods_are_matched_by_namespace_and_name() {
        let map = [(("a".to_owned(), "web".to_owned()), sample(5, 7))];
        let source = UsageSource::Pods(Arc::new(map.into_iter().collect()), None);
        let rows = [row(Some("a"), "web"), row(Some("b"), "web")];
        let values = source.values(&rows);
        assert_eq!(values.text(ColumnRole::CpuUsage, 0).unwrap(), "5m");
        assert_eq!(values.text(ColumnRole::CpuUsage, 1).unwrap(), MISSING_TEXT);
    }

    #[test]
    fn small_use_rounds_up_and_a_huge_value_is_not_unknown() {
        let tiny = Usage {
            cpu: Cpu::from_nanos(1),
            memory: Memory::from_bytes(1),
        };
        let huge = Usage {
            cpu: Cpu::from_nanos(u64::MAX),
            memory: Memory::from_bytes(u64::MAX),
        };
        let values = collect(&[Some(tiny), Some(huge)]);
        assert_eq!(values.text(ColumnRole::CpuUsage, 0).unwrap(), "1m");
        assert_eq!(values.text(ColumnRole::MemoryUsage, 0).unwrap(), "1Mi");
        assert_ne!(values.text(ColumnRole::CpuUsage, 1).unwrap(), MISSING_TEXT);
        assert_ne!(
            values.text(ColumnRole::MemoryUsage, 1).unwrap(),
            MISSING_TEXT
        );
    }

    #[test]
    fn sorting_is_numeric_stable_and_keeps_unknown_last_both_ways() {
        let rows = [
            row(None, "ten"),
            row(None, "none"),
            row(None, "nine"),
            row(None, "also-nine"),
        ];
        let values = nodes(&[("ten", 10, 1), ("nine", 9, 2), ("also-nine", 9, 3)]).values(&rows);
        let order = [0, 1, 2, 3];
        let up = values.sorted(&order, ColumnRole::CpuUsage, false).unwrap();
        assert_eq!(&*up, &[2, 3, 0, 1]);
        let down = values.sorted(&order, ColumnRole::CpuUsage, true).unwrap();
        assert_eq!(&*down, &[0, 2, 3, 1]);
        let memory = values
            .sorted(&order, ColumnRole::MemoryUsage, true)
            .unwrap();
        assert_eq!(&*memory, &[3, 2, 0, 1]);
        assert!(values.sorted(&order, ColumnRole::Value, false).is_none());
    }

    #[test]
    fn a_stored_row_takes_forty_nine_bytes() {
        let rows: Vec<_> = (0..4).map(|i| row(None, &i.to_string())).collect();
        let values = UsageSource::Unknown.values(&rows);
        let bytes = std::mem::size_of_val(&*values.known)
            + std::mem::size_of_val(&*values.cpu)
            + std::mem::size_of_val(&*values.memory)
            + std::mem::size_of_val(&*values.cpu_scale)
            + std::mem::size_of_val(&*values.memory_scale);
        assert_eq!(bytes, 49 * rows.len());
    }

    #[test]
    fn saved_usage_columns_are_reserved_while_the_first_poll_is_pending() {
        let server: Arc<[Column]> = vec![Column::synthetic(
            "Name",
            ColumnType::String,
            ColumnRole::Name,
        )]
        .into();
        let key = |role| Column::synthetic("", ColumnType::Number, role).key();
        let saved: SavedColumnWidths = [
            (key(ColumnRole::Name), 20),
            (key(ColumnRole::CpuUsage), 16),
            (key(ColumnRole::MemoryUsage), 16),
        ]
        .into();
        let mut usage = ListUsage::reserving(&KindId::pods(), &saved);
        assert_eq!(usage.source(), &UsageSource::Hidden);
        let reserved = usage.columns_for(&server);
        assert_eq!(reserved.len(), 3);
        assert_eq!(
            usage.cell(ColumnRole::CpuUsage, 0),
            None,
            "blank, not unknown"
        );
        // The poll's answer keeps the very columns; "not installed" removes them once.
        assert!(usage.set_source(UsageSource::Unknown));
        assert!(Arc::ptr_eq(&usage.columns_for(&server), &reserved));
        assert!(usage.set_source(UsageSource::NotInstalled));
        assert_eq!(usage.columns_for(&server).len(), 1);
        // A feed that restarts later does not bring them back.
        assert!(usage.set_source(UsageSource::Hidden));
        assert_eq!(usage.columns_for(&server).len(), 1);

        // Without both saved keys, or for a kind with no usage, nothing is reserved.
        let mut only_cpu = saved.clone();
        only_cpu.remove(&key(ColumnRole::MemoryUsage));
        for usage in [
            ListUsage::reserving(&KindId::pods(), &only_cpu),
            ListUsage::reserving(&KindId::pods(), &SavedColumnWidths::new()),
            ListUsage::reserving(&KindId::new("", "services"), &saved),
        ] {
            let mut usage = usage;
            assert_eq!(usage.columns_for(&server).len(), 1);
        }
    }

    #[test]
    fn columns_show_only_with_a_source_and_are_shared() {
        let server: Arc<[Column]> = vec![Column::synthetic(
            "Name",
            ColumnType::String,
            ColumnRole::Name,
        )]
        .into();
        let mut usage = ListUsage::default();
        assert!(Arc::ptr_eq(&usage.columns_for(&server), &server));

        assert!(usage.set_source(UsageSource::NotInstalled));
        assert_eq!(usage.hint().as_deref(), Some(NOT_INSTALLED_HINT));
        assert!(Arc::ptr_eq(&usage.columns_for(&server), &server));

        assert!(usage.set_source(UsageSource::Unknown));
        assert!(!usage.set_source(UsageSource::Unknown));
        let shown = usage.columns_for(&server);
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[1].key(), "flint:cpu-usage");
        assert_eq!(shown[2].key(), "flint:memory-usage");
        assert!(Arc::ptr_eq(&usage.columns_for(&server), &shown));
    }

    #[test]
    fn no_feed_has_its_own_hint_and_no_columns() {
        assert_eq!(
            UsageSource::of(UsageSubject::Pods, None),
            UsageSource::NoFeed
        );
        let mut usage = ListUsage::default();
        assert_eq!(usage.hint(), None);
        usage.set_source(UsageSource::NoFeed);
        assert_eq!(usage.hint().as_deref(), Some(NO_FEED_HINT));
        assert_ne!(NO_FEED_HINT, NOT_INSTALLED_HINT);
        let server: Arc<[Column]> = vec![Column::synthetic(
            "Name",
            ColumnType::String,
            ColumnRole::Name,
        )]
        .into();
        assert!(Arc::ptr_eq(&usage.columns_for(&server), &server));
    }

    #[test]
    fn only_losing_the_readings_invalidates_running_jobs() {
        let mut usage = ListUsage::default();
        usage.set_source(one_pod(sample(1, 1)));
        let before = usage.generation();
        usage.set_source(one_pod(sample(2, 2)));
        assert_eq!(usage.generation(), before);
        usage.set_source(UsageSource::NotInstalled);
        assert_ne!(usage.generation(), before);
    }

    #[test]
    fn a_reading_with_no_known_budget_says_so_and_a_node_needs_allocatable() {
        let key = ("a".to_owned(), "web".to_owned());
        let source = UsageSource::Pods(
            Arc::new([(key, sample(10, 10))].into_iter().collect()),
            None,
        );
        let values = source.values(&[web_row()]);
        assert_eq!(
            values
                .hover(ColumnRole::CpuUsage, 0, &KindSnapshot::default())
                .unwrap(),
            "Using 10m\nRequest and limit: unknown"
        );

        use flint_core::telemetry::{Allocatable, NodeCapacity, Reserved};
        let capacity = ClusterCapacity {
            nodes: Arc::new([NodeCapacity {
                name: "n1".into(),
                allocatable: Allocatable::default(),
                requests: Reserved {
                    cpu: Some(Cpu::from_nanos(1_000_000_000)),
                    memory: None,
                },
                limits: Reserved::default(),
                pods: None,
            }]),
        };
        let source = UsageSource::Nodes(
            Arc::new([("n1".to_owned(), usage(2000, 5))].into_iter().collect()),
            Some(capacity),
        );
        let values = source.values(&[row(None, "n1")]);
        assert_eq!(
            values.bar(ColumnRole::CpuUsage, 0, &Thresholds::default()),
            None
        );
        assert_eq!(values.text(ColumnRole::CpuUsage, 0).unwrap(), "2000m");
    }

    fn columns() -> [Column; 3] {
        [
            Column::synthetic("Name", ColumnType::String, ColumnRole::Name),
            Column::synthetic("CPU", ColumnType::Number, ColumnRole::CpuUsage),
            Column::synthetic("Memory", ColumnType::Number, ColumnRole::MemoryUsage),
        ]
    }

    fn widths_of(values: &UsageValues) -> Vec<usize> {
        let mut widths = vec![20];
        fit_widths(&mut widths, &columns(), values.widths());
        widths
    }

    // #1422: a column is as wide as its values and header, with room for a bar only when some
    // row has one.
    #[test]
    fn usage_columns_are_as_wide_as_their_values_and_bars() {
        let headers = ["CPU".len() + 2, "Memory".len() + 2];
        assert_eq!(
            widths_of(&UsageValues::default()),
            [20, headers[0], headers[1]]
        );
        let short = collect(&[Some(usage(6, 15)), None]);
        assert_eq!(widths_of(&short), [20, headers[0], headers[1]]);
        assert_eq!(
            short.widths().slot_chars(ColumnRole::CpuUsage),
            USAGE_MIN_CHARS
        );

        let huge = Usage {
            cpu: Cpu::from_nanos(1),
            memory: "5Pi".parse().unwrap(),
        };
        let big = collect(&[Some(usage(3, 1)), Some(huge)]);
        assert_eq!(widths_of(&big), [20, headers[0], "5368709120Mi".len()]);

        // One row with a CPU limit: its column has bars, the Memory column has none.
        let limit = Scale::new(None, Some(100_000_000));
        let values = UsageValues::collect(
            [
                RowUsage::measured(usage(6, 15), limit, Scale::default()),
                RowUsage::measured(usage(250, 15), Scale::default(), Scale::default()),
            ]
            .into_iter(),
            false,
        );
        let cpu = "250m".len() + MARKER_CHARS + BAR_CHARS;
        assert_eq!(widths_of(&values), [20, cpu, headers[1]]);
        assert!(values.widths().has_bars(ColumnRole::CpuUsage));
        assert!(!values.widths().has_bars(ColumnRole::MemoryUsage));
    }

    // A read that fails, or comes back without budgets, takes no bar's room away.
    #[test]
    fn a_failed_read_keeps_the_room_for_bars() {
        let rows = [row(None, "n1")];
        let limited = |limit| {
            UsageValues::collect(
                [RowUsage::measured(usage(250, 15), limit, Scale::default())].into_iter(),
                false,
            )
        };
        let bars = |list: &ListUsage| list.widths().has_bars(ColumnRole::CpuUsage);
        let mut list = ListUsage::default();
        list.set_source(nodes(&[("n1", 250, 15)]));
        list.set_values(1, Arc::new(limited(Scale::new(None, Some(1_000_000_000)))));
        assert!(bars(&list));
        let before = list.widths();
        list.set_source(UsageSource::Unknown);
        assert_eq!(list.widths(), before, "before the rows are read again");
        list.set_values(2, Arc::new(UsageSource::Unknown.values(&rows)));
        assert_eq!(list.widths(), before);
        // A read that compares the row and finds no limit says there is no bar.
        list.set_values(3, Arc::new(limited(Scale::default())));
        assert!(!bars(&list));
    }

    // A read that covers only some rows says nothing of the others' bars.
    #[test]
    fn a_partial_read_keeps_the_room_for_bars() {
        let limit = Scale::new(None, Some(1_000_000_000));
        let measured = |scale| RowUsage::measured(usage(250, 15), scale, Scale::default());
        let read = |rows: Vec<RowUsage>| UsageValues::collect(rows.into_iter(), false).widths();
        let bars = |widths: UsageWidths| widths.has_bars(ColumnRole::CpuUsage);
        let before = read(vec![measured(limit), measured(Scale::default())]);
        assert!(bars(before));
        for missing in [
            RowUsage::unknown(),
            RowUsage::budget_unknown(usage(250, 15)),
        ] {
            let partial = read(vec![missing, measured(Scale::default())]);
            assert!(bars(partial.after(before)));
            assert!(!bars(partial), "nothing kept, nothing reserved");
        }
        let full = read(vec![RowUsage::idle(), measured(Scale::default())]);
        assert!(
            !bars(full.after(before)),
            "every row read, and none has one"
        );
    }

    #[test]
    fn widths_over_several_clusters_hold_the_widest_of_each() {
        let mut widths = collect(&[Some(usage(12_345, 1))]).widths();
        widths.merge(UsageWidths::for_tests([4, 9], true));
        assert_eq!(widths, UsageWidths::for_tests([6, 9], true));
    }

    // Readings that come back after a pause must fit where the columns were judged to fit.
    #[test]
    fn a_column_without_readings_is_expected_as_wide_as_it_was_drawn() {
        let mut usage = ListUsage::default();
        let memory = &columns()[2];
        assert_eq!(usage.expected_chars(memory), "Memory".len() + 2);
        usage.note_drawn(ColumnRole::MemoryUsage, 17);
        assert_eq!(usage.expected_chars(memory), 17);
        assert_eq!(usage.expected_chars(&columns()[1]), "CPU".len() + 2);
    }
}
