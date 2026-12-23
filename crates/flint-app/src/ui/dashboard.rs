//! A cluster's dashboard (#101, ADR-0017): what needs attention now, CPU and memory over the last
//! hour, and recent Warning events.
//!
//! [`DashboardModel`] is a plain view model built from core types, so every state can be tested
//! without a window. [`DashboardView`] only draws it, and asks for a filtered list through
//! [`DashboardEvent`].
//!
//! Missing data is never shown as zero: a count that could not be read says so, and its tile does
//! not open a list.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::Arc;

use flint_core::dashboard::{
    ProblemCategory, WARNING_EVENT_WINDOW, count_pending_claims, count_recent_warnings,
};
use flint_core::display::is_invisible;
use flint_core::metrics::{MetricsError, POLL_INTERVAL};
use flint_core::metrics_trend::{STEPS_PER_HOUR, TrendResource, TrendScope, TrendStore};
use flint_core::rollout::{COMPLETE_WINDOW, Rollout, RolloutState};
use flint_core::telemetry::{
    Availability, CheckFailure, FailureCause, KindCheck, MetricsCheck, TelemetrySnapshot,
    UsageRead, WatchedKind,
};
use flint_core::thresholds::{ThresholdLevel, ThresholdMetric, Thresholds};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;
use k8s_openapi::api::core::v1::{Event as KubeEvent, PersistentVolumeClaim};
use serde::{Deserialize, Deserializer, de};

use super::focus::{RevealBlocks, Reveals, cycle_focus_within};
use super::registry::{Bind, OnView, OpenObject, OpenView, RecordObject};

#[path = "cluster_card.rs"]
pub(in crate::ui) mod cluster_card;
#[path = "cross_cluster_problems.rs"]
pub(in crate::ui) mod cross_cluster;
#[path = "dashboard_feed.rs"]
mod feed;
#[path = "dashboard_held.rs"]
pub(in crate::ui) mod held;
#[path = "dashboard_overview.rs"]
pub(in crate::ui) mod overview;
pub(in crate::ui) use overview::HELM_RELEASES_KIND;
#[path = "dashboard_focus.rs"]
mod row_focus;
#[path = "dashboard_rows.rs"]
mod rows;
#[path = "set_dashboard.rs"]
pub(in crate::ui) mod set;
#[cfg(any(test, feature = "automation"))]
#[path = "set_dashboard_state.rs"]
mod set_state;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only tests ask a sparkline if it is empty")
)]
#[path = "sparkline.rs"]
mod sparkline;
#[cfg(any(test, feature = "automation"))]
#[path = "dashboard_state.rs"]
mod state;
#[path = "dashboard_tiles.rs"]
mod tiles;
#[path = "dashboard_unready.rs"]
mod unready;

use feed::DrawnLinks;
pub(in crate::ui) use feed::{FEED_START_TIMEOUT, FeedId, LastOverview};
pub use feed::{ProblemList, ProblemLists};
#[cfg(test)]
pub(in crate::ui) use feed::{lists_of, slot_to_read};
#[cfg(test)]
pub(in crate::ui) use overview::ProblemRow;
pub(in crate::ui) use overview::ProblemsPanel;
use overview::{
    CapacityPanel, InventoryPanel, OpenScope, capacity_panel, inventory_panel, problems_panel,
};
#[cfg(test)]
pub(in crate::ui) use rows::overview_for_test;
use sparkline::SparklineShape;

/// Home cards and the cluster overview resolve a count to the same resource list.
pub(in crate::ui) fn counted_list<'a>(
    lists: &'a ProblemLists,
    category: ProblemCategory,
    kind: Option<&str>,
) -> Option<&'a ProblemList> {
    let lists = lists.get(&category)?;
    match (category, kind, lists.as_slice()) {
        (ProblemCategory::ShortWorkloads, Some(kind), _) => {
            lists.iter().find(|list| list.kind == kind)
        }
        (ProblemCategory::ExternalSecrets, None, _) => feed::preferred_external_secrets_list(lists),
        (_, None, [list]) => Some(list),
        _ => None,
    }
}

/// The most Warning events listed.
pub const MAX_WARNING_ROWS: usize = 20;
/// The rows kept for Warning events however many rollouts are under way.
const WARNING_ROWS_BESIDE_ROLLOUTS: usize = 5;
/// The longest event message kept, in characters.
const MAX_MESSAGE_CHARS: usize = 300;
/// Why a row's actions are off while what it shows is not the running feed's.
const READING_AGAIN: &str = "Flint is reading this cluster again, so this row may be out of date";
/// How many of the newest steps may hold the current value. The series allows for one poll still
/// on its way; a second covers a slow poll without passing off an old sample as current.
const CURRENT_VALUE_STEPS: usize = 2;
/// What a tile shows in place of a number it does not have.
pub const NO_VALUE: &str = "—";
/// The metrics-server release the install command applies. Pinned, so the command a user copies
/// installs the same manifest later as it does now. Matches `scripts/cluster-fixtures.sh`, the
/// release the cluster tests run against.
const METRICS_SERVER_VERSION: &str = "v0.9.1";

/// How to install metrics-server on the cluster `context` names, shown when the cluster does not
/// serve the metrics API. The context is passed explicitly, so the command acts on the cluster on
/// screen and not on whatever the shell's current context is. `None` for a name that cannot be
/// shown unambiguously: empty (kubectl reads `--context ''` as no override), or holding a control
/// or invisible character.
pub fn install_command(context: &str) -> Option<String> {
    showable(context).then(|| {
        format!(
            "kubectl --context {} apply -f https://github.com/kubernetes-sigs/metrics-server/\
         releases/download/{METRICS_SERVER_VERSION}/components.yaml",
            shell_word(context)
        )
    })
}

/// Whether a context's name can be shown in a command without misleading.
pub(in crate::ui) fn showable(context: &str) -> bool {
    !context.is_empty()
        && !context
            .chars()
            .any(|c| c.is_control() || flint_core::display::is_invisible(c))
}

/// `value` as one POSIX shell word: left bare when it holds only characters the shell never
/// treats specially, otherwise in single quotes with each embedded quote closed and escaped.
pub(in crate::ui) fn shell_word(value: &str) -> String {
    let plain = !value.is_empty()
        && !value.starts_with('-')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':' | '/' | '@'));
    if plain {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// What the hint says in place of the install command when the context's name cannot be shown
/// safely.
pub const INSTALL_NEEDS_RENAME: &str = "Rename this cluster's context in your kubeconfig, then install \
metrics-server with kubectl.";
/// What the hint says above the install command.
pub const INSTALL_HINT: &str = "CPU and memory need metrics-server, which this cluster does not \
                                have. To install it:";
/// What the Warning events list says when there are none.
pub const NO_WARNINGS: &str = "No Warning events or rollouts in the last hour.";
/// Shown until the first cluster read.
pub const CHECKING_CLUSTER: &str = "Checking this cluster…";
pub(in crate::ui) const START_FAILED: &str = "Flint could not start reading this cluster.";
/// What a cluster without metrics-server says where usage would show.
pub const NO_METRICS_SERVER: &str = "No metrics-server installed.";
/// What the metrics section says before the first poll has finished.
pub const METRICS_WAITING: &str = "Waiting for the first metrics sample.";

/// Open the list behind a problem tile.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = dashboard, no_json)]
pub struct OpenProblemList {
    pub category: ProblemCategory,
}

/// The registry probes an action with its default.
impl Default for OpenProblemList {
    fn default() -> Self {
        Self {
            category: ProblemCategory::ALL[0],
        }
    }
}

impl<'de> Deserialize<'de> for OpenProblemList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            category: String,
        }
        let args = Args::deserialize(deserializer)?;
        ProblemCategory::ALL
            .into_iter()
            .find(|category| category_name(*category) == args.category)
            .map(|category| Self { category })
            .ok_or_else(|| de::Error::custom(format!("unknown category {:?}", args.category)))
    }
}

/// The kinds the short-workloads tile counts, as `OpenView` takes them.
pub const SHORT_WORKLOAD_KINDS: [&str; 3] = ["deployments", "statefulsets", "daemonsets"];

/// Open one kind of the short workloads, when the tile counts several.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = dashboard, no_json)]
pub struct OpenShortWorkloads {
    pub kind: &'static str,
}

/// The registry probes an action with its default.
impl Default for OpenShortWorkloads {
    fn default() -> Self {
        Self {
            kind: SHORT_WORKLOAD_KINDS[0],
        }
    }
}

impl<'de> Deserialize<'de> for OpenShortWorkloads {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            kind: String,
        }
        let args = Args::deserialize(deserializer)?;
        SHORT_WORKLOAD_KINDS
            .into_iter()
            .find(|kind| *kind == args.kind)
            .map(|kind| Self { kind })
            .ok_or_else(|| de::Error::custom(format!("unknown kind {:?}", args.kind)))
    }
}

/// The window the dashboard draws from the cluster's retained samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HistoryRange {
    FifteenMinutes,
    #[default]
    OneHour,
    SixHours,
    OneDay,
}

impl HistoryRange {
    const ALL: [Self; 4] = [
        Self::FifteenMinutes,
        Self::OneHour,
        Self::SixHours,
        Self::OneDay,
    ];

    pub(in crate::ui) fn steps(self) -> usize {
        match self {
            Self::FifteenMinutes => STEPS_PER_HOUR / 4,
            Self::OneHour => STEPS_PER_HOUR,
            Self::SixHours => 6 * STEPS_PER_HOUR,
            Self::OneDay => 24 * STEPS_PER_HOUR,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::FifteenMinutes => "15 min",
            Self::OneHour => "1 h",
            Self::SixHours => "6 h",
            Self::OneDay => "24 h",
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::FifteenMinutes => "15m",
            Self::OneHour => "1h",
            Self::SixHours => "6h",
            Self::OneDay => "24h",
        }
    }
}

pub const HISTORY_RANGES: [&str; 4] = [
    HistoryRange::FifteenMinutes.name(),
    HistoryRange::OneHour.name(),
    HistoryRange::SixHours.name(),
    HistoryRange::OneDay.name(),
];

#[derive(Clone, Debug, Default, PartialEq, Action)]
#[action(namespace = dashboard, no_json)]
pub struct SetHistoryRange {
    pub range: HistoryRange,
}

impl<'de> Deserialize<'de> for SetHistoryRange {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            range: String,
        }
        let args = Args::deserialize(deserializer)?;
        HistoryRange::ALL
            .into_iter()
            .find(|range| range.name() == args.range)
            .map(|range| Self { range })
            .ok_or_else(|| de::Error::custom(format!("unknown history range {:?}", args.range)))
    }
}

/// Each category as [`OpenProblemList`] names it, in [`ProblemCategory::ALL`] order.
pub const CATEGORY_NAMES: [&str; ProblemCategory::ALL.len()] = [
    category_name(ProblemCategory::ALL[0]),
    category_name(ProblemCategory::ALL[1]),
    category_name(ProblemCategory::ALL[2]),
    category_name(ProblemCategory::ALL[3]),
    category_name(ProblemCategory::ALL[4]),
    category_name(ProblemCategory::ALL[5]),
    category_name(ProblemCategory::ALL[6]),
    category_name(ProblemCategory::ALL[7]),
    category_name(ProblemCategory::ALL[8]),
    category_name(ProblemCategory::ALL[9]),
    category_name(ProblemCategory::ALL[10]),
    category_name(ProblemCategory::ALL[11]),
    category_name(ProblemCategory::ALL[12]),
    category_name(ProblemCategory::ALL[13]),
];

const fn category_name(category: ProblemCategory) -> &'static str {
    match category {
        ProblemCategory::FailingPods => "failing_pods",
        ProblemCategory::NotReadyNodes => "not_ready_nodes",
        ProblemCategory::WarningEvents => "warning_events",
        ProblemCategory::PendingClaims => "pending_claims",
        ProblemCategory::FailedJobs => "failed_jobs",
        ProblemCategory::ShortWorkloads => "short_workloads",
        ProblemCategory::Hpas => "hpas",
        ProblemCategory::Keda => "keda",
        ProblemCategory::Karpenter => "karpenter",
        ProblemCategory::ExternalSecrets => "external-secrets",
        ProblemCategory::ArgoApplications => "argo-applications",
        ProblemCategory::FluxKustomizations => "flux-kustomizations",
        ProblemCategory::FluxHelmReleases => "flux-helm-releases",
        ProblemCategory::HelmReleases => "helm-releases",
    }
}

actions!(
    dashboard,
    [
        /// Move focus to the next link on the cluster overview.
        FocusNextLink,
        /// Move focus to the previous link on the cluster overview.
        FocusPreviousLink,
        /// Show every problem row of the cluster overview, or only its top rows.
        ToggleOverviewProblems,
        /// Show every node row of the cluster overview, or only the most allocated.
        ToggleOverviewNodes,
        /// Copy the command that installs metrics-server.
        CopyInstallCommand
    ]
);

/// What the dashboard asks of whoever hosts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DashboardEvent {
    /// Show the list filtered to this category.
    OpenFilteredList(ProblemCategory),
    /// Show this kind's short workloads.
    OpenShortWorkloads(&'static str),
    /// Show this kind's held objects.
    OpenHeldObjects(&'static str),
    /// A row's object was not opened. Holds why, to show.
    CannotOpen(String),
    /// Another history range was picked.
    HistoryRangeChanged(HistoryRange),
    /// Put this command on the clipboard.
    Copy(String),
}

/// Why a dashboard read has no current value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Missing {
    Loading,
    Because(String),
}

impl Missing {
    pub(super) const fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    fn activity_note(&self, subject: &str) -> String {
        match self {
            Self::Loading => format!("Checking {subject}…"),
            Self::Because(why) => format!("{subject} cannot be checked: {why}"),
        }
    }

    fn tile_note(&self) -> String {
        match self {
            Self::Loading => "Checking…".to_owned(),
            Self::Because(why) => format!("Cannot be checked: {why}"),
        }
    }
}

/// What the dashboard is built from. Events and claims are read apart from the telemetry feed, so
/// the caller passes `None` for a list whose own read failed or is stale.
#[derive(Clone, Debug)]
pub struct DashboardInput<'a> {
    pub snapshot: &'a TelemetrySnapshot,
    pub trends: &'a TrendStore,
    pub thresholds: &'a Thresholds,
    pub warning_events: Option<&'a [KubeEvent]>,
    pub pending_claims: Option<&'a [PersistentVolumeClaim]>,
    /// Why there is no Warning events list. Only used when that list is missing.
    pub events_missing: Missing,
    /// Why there is no claims list. Only used when that list is missing.
    pub claims_missing: Missing,
    /// Each node's live usage, as last polled.
    pub node_usage: &'a UsageRead<String>,
    /// The API server of this cluster, which a row's click must still be talking to.
    pub server: Option<&'a str>,
    pub now: Timestamp,
}

/// Everything the view draws.
#[derive(Clone, Debug, PartialEq)]
pub struct DashboardModel {
    pub status: DashboardStatus,
    pub tiles: Vec<ProblemTile>,
    pub problems: ProblemsPanel,
    /// The problem rows as their menu needs them: the same list Home draws, of this cluster.
    pub actions: cross_cluster::CrossClusterProblems,
    /// Why the rows' actions are off, while the values are an earlier feed's.
    pub actions_off: Option<&'static str>,
    pub warnings: WarningsPanel,
    pub capacity: CapacityPanel,
    pub unready: unready::UnreadyNodes,
    pub metrics: MetricsPanel,
    pub inventory: InventoryPanel,
    /// What is paused, held or protected: no problem, and said apart from them.
    pub held: Arc<flint_core::held::HeldObjects>,
}

/// Whether the cluster could be checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DashboardStatus {
    Starting,
    Checked,
    /// Some kinds could not be read; the text names them.
    Partial(String),
    /// Nothing could be read; the text says why, when that is known.
    CannotBeChecked(String),
}

/// One problem count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProblemTile {
    pub category: ProblemCategory,
    pub label: &'static str,
    /// `None` when it could not be read.
    pub count: Option<u32>,
    /// What to show while the count is missing.
    pub missing: Missing,
    pub level: ThresholdLevel,
}

impl ProblemTile {
    /// The number as shown.
    pub fn value(&self) -> String {
        self.count
            .map_or_else(|| NO_VALUE.to_owned(), |count| count.to_string())
    }

    /// Whether the tile opens a list. A count that could not be read has no list to trust, and
    /// Helm releases are no resource list: their problem rows open the Helm releases tab.
    pub fn opens_list(&self) -> bool {
        self.count.is_some() && self.category.has_list()
    }

    /// Whether the tile is left out: a count shown only when it is not zero, at zero. One that
    /// could not be read stays, so a missing check never looks healthy.
    pub fn hidden(&self) -> bool {
        self.category.hidden_when_zero() && self.count == Some(0)
    }

    /// The tile in one line, for accessibility and tests.
    pub fn description(&self) -> String {
        match self.count {
            Some(count) => format!("{}: {count}", self.label),
            None => match &self.missing {
                Missing::Loading => format!("{}: checking…", self.label),
                Missing::Because(why) => format!("{}: cannot be checked: {why}", self.label),
            },
        }
    }
}

/// The CPU and memory section.
#[derive(Clone, Debug, PartialEq)]
pub enum MetricsPanel {
    /// No poll has finished.
    Waiting,
    /// The cluster does not serve the metrics API; holds the command that installs it there.
    NotInstalled { install_command: Option<String> },
    /// The two tiles, with why they are out of date when the last poll failed.
    Tiles {
        cpu: MetricTile,
        memory: MetricTile,
        notice: Option<String>,
    },
}

/// One resource's current value and history.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricTile {
    pub label: &'static str,
    /// `None` when there is no current sample.
    pub value: Option<String>,
    /// Whole percent of allocatable for the displayed sample.
    pub used_percent: Option<u64>,
    /// The current sample against this cluster's allocatable and threshold.
    pub level: ThresholdLevel,
    pub kept_steps: usize,
    /// The configured percentage and its value in the units of the series, when known.
    pub threshold_percent: u32,
    pub threshold: Option<u64>,
    pub shape: Arc<SparklineShape>,
}

impl MetricTile {
    /// The value as shown.
    pub fn shown_value(&self) -> &str {
        self.value.as_deref().unwrap_or(NO_VALUE)
    }

    fn current_description(&self, value: &str) -> String {
        let warning = if self.level == ThresholdLevel::Warning {
            " (over its threshold)"
        } else {
            ""
        };
        format!("{}: {value}{warning}", self.label)
    }

    pub fn description(&self) -> String {
        format!(
            "{}, threshold {}%",
            self.current_description(self.shown_value()),
            self.threshold_percent
        )
    }

    fn chart_label(&self, span: &str) -> String {
        format!(
            "{} history, {span}. Left and Right step through the chart; Home and End jump to the ends.",
            self.label
        )
    }

    pub(in crate::ui) fn history(&self, range: HistoryRange) -> SparklineShape {
        self.shape
            .tail(range.steps().min(self.kept_steps))
            .with_threshold(self.threshold)
    }
}

/// Duration covered by a number of poll slots. Keep sub-minute collections readable.
pub(in crate::ui) fn history_span(steps: usize) -> String {
    if steps == 0 {
        return "0 min".into();
    }
    if steps.is_multiple_of(STEPS_PER_HOUR) {
        return format!("{} h", steps / STEPS_PER_HOUR);
    }
    let seconds = steps as u64 * POLL_INTERVAL.as_secs();
    if seconds < 60 {
        format!("{seconds} s")
    } else {
        format!("{} min", seconds / 60)
    }
}

/// Count slots from the first reading, including missed polls since then.
fn collected_steps(values: &[Option<u64>]) -> usize {
    values
        .iter()
        .position(Option::is_some)
        .map_or(0, |first| values.len() - first)
}

/// Explain a retention cap first, otherwise report the span since the first collected sample.
/// Missed polls inside that span remain visible as gaps.
fn history_note(range_steps: usize, kept_steps: usize, values: &[Option<u64>]) -> Option<String> {
    if range_steps > kept_steps {
        let verb = if kept_steps == STEPS_PER_HOUR {
            "is"
        } else {
            "are"
        };
        return Some(format!(
            "Only the last {} {verb} kept for this cluster.",
            history_span(kept_steps)
        ));
    }
    let values = &values[values.len().saturating_sub(range_steps)..];
    let collected = collected_steps(values);
    (collected < range_steps).then(|| {
        format!(
            "{} of {} collected so far",
            history_span(collected),
            history_span(range_steps)
        )
    })
}

/// The recent activity section: Warning events and Deployment rollouts.
#[derive(Clone, Debug, PartialEq)]
pub enum WarningsPanel {
    Unavailable(Missing),
    /// Newest first, at most [`MAX_WARNING_ROWS`], out of `total`.
    Rows {
        rows: Vec<WarningRow>,
        total: usize,
        /// Why the other activity source has no rows.
        notice: Option<String>,
        /// The notice only says the other source is still being read.
        loading: bool,
    },
}

/// One Warning event, or one Deployment's rollout. All text from the cluster is cleaned for
/// display.
#[derive(Clone, Debug, PartialEq)]
pub struct WarningRow {
    pub age: String,
    pub reason: String,
    /// `Pod shop/web-0`.
    pub object: String,
    pub message: String,
    /// How many times it happened.
    pub occurrences: u32,
    /// The object it happened to, unless the event does not name one exactly.
    pub open: Option<OpenObject>,
    /// That object's UID, when the event identifies it by one.
    pub object_uid: Option<String>,
    /// This event among the rows: stays the same as rows above it come and go.
    pub key: String,
    /// Set when the row is a Deployment's rollout rather than a Warning event. A rollout is one
    /// row that changes state, and its key is its Deployment's.
    pub rollout: Option<RolloutState>,
}

impl WarningRow {
    /// The row in one line, for accessibility and tests.
    pub fn label(&self) -> String {
        let repeats = if self.occurrences > 1 {
            format!(" (x{})", self.occurrences)
        } else {
            String::new()
        };
        format!(
            "{} {} {}{repeats}: {}",
            self.age, self.reason, self.object, self.message
        )
    }
}

impl DashboardModel {
    /// The dashboard of `input`.
    pub fn build(input: &DashboardInput<'_>) -> Self {
        let snapshot = input.snapshot;
        let scope = OpenScope {
            cluster: snapshot.cluster.to_string(),
            server: input.server.map(str::to_owned),
        };
        let readable = matches!(
            snapshot.availability,
            Availability::Checked | Availability::Partial
        );
        let (capacity, unready) = capacity(input, &scope, polled_recently(input));
        Self {
            status: status(&snapshot.availability, snapshot),
            tiles: ProblemCategory::ALL
                .into_iter()
                .map(|category| tile(category, input))
                .collect(),
            problems: problems_panel(
                &cluster_card::counted_problems(snapshot),
                snapshot.settling.len(),
                snapshot.suppressed_count,
                readable,
                !snapshot.unchecked.is_empty() || !snapshot.unverified.is_empty(),
                &scope,
                input.now,
            ),
            actions: Default::default(),
            actions_off: None,
            warnings: warnings(input, &scope),
            capacity,
            unready,
            metrics: metrics(input),
            inventory: inventory_panel(&snapshot.inventory, &snapshot.version, &scope),
            held: Arc::clone(&snapshot.held),
        }
    }
}

/// Whether the cluster's node metrics were polled lately, whichever nodes answered: by the rule
/// that says whether the history holds a current value, but not from the cluster's total, which
/// one silent node leaves out.
fn polled_recently(input: &DashboardInput<'_>) -> bool {
    let times: Vec<Option<Timestamp>> = input
        .trends
        .sample_times(&input.snapshot.cluster, input.now)
        .map(Iterator::collect)
        .unwrap_or_default();
    times
        .iter()
        .rev()
        .take(CURRENT_VALUE_STEPS)
        .any(Option::is_some)
}

/// The capacity panel and the nodes it leaves out. It shows the usage of the nodes that reported
/// in the latest poll while that poll is recent (`polled`): none from a feed that is not being
/// read, such as a paused or held one, nor once the samples are old.
fn capacity(
    input: &DashboardInput<'_>,
    scope: &OpenScope,
    polled: bool,
) -> (CapacityPanel, unready::UnreadyNodes) {
    let snapshot = input.snapshot;
    let readable = matches!(
        snapshot.availability,
        Availability::Checked | Availability::Partial
    );
    let usage = if readable && polled {
        input.node_usage
    } else {
        &UsageRead::Waiting
    };
    let mut capacity = capacity_panel(snapshot.capacity.as_ref(), usage);
    let unready = unready::leave_out(
        &mut capacity,
        snapshot.capacity.as_ref(),
        &snapshot.unready_nodes,
    );
    bind_capacity(&mut capacity, scope, input.thresholds);
    (capacity, unready)
}

/// What a capacity panel cannot know by itself: how full each card's usage is against the
/// cluster's thresholds, and the node each row opens.
fn bind_capacity(panel: &mut CapacityPanel, scope: &OpenScope, thresholds: &Thresholds) {
    let CapacityPanel::Known { cards, rows, .. } = panel else {
        return;
    };
    let metrics = [ThresholdMetric::CpuPercent, ThresholdMetric::MemoryPercent];
    for (card, metric) in cards.iter_mut().zip(metrics) {
        card.used_level = thresholds.evaluate(metric, card.used_percent.map(u64::from));
    }
    for row in rows {
        row.open = Some(scope.object("nodes".to_owned(), "", &row.node));
    }
}

impl DashboardModel {
    /// Builds the capacity again, now that the trends said whether the latest poll is recent.
    fn read_usage(&mut self, input: &DashboardInput<'_>, polled: bool) {
        let scope = OpenScope {
            cluster: input.snapshot.cluster.to_string(),
            server: input.server.map(str::to_owned),
        };
        (self.capacity, self.unready) = capacity(input, &scope, polled);
    }

    /// Says a cluster whose feed never began could not be read, in place of "Checking…" forever.
    /// Nothing that was waiting turns into a value.
    pub(super) fn could_not_start_reading(&mut self) {
        self.status = DashboardStatus::CannotBeChecked(START_FAILED.to_owned());
        for tile in &mut self.tiles {
            if tile.count.is_none() {
                tile.missing = Missing::Because("could not start reading this cluster".to_owned());
            }
        }
    }

    /// Whether `action` is one of the problem or Warning rows' links.
    pub(in crate::ui) fn links_object(&self, action: &OpenObject) -> bool {
        matches!(&self.problems, ProblemsPanel::Rows { rows, .. }
            if rows.iter().any(|row| row.open == *action))
            || matches!(&self.warnings, WarningsPanel::Rows { rows, .. }
                if rows.iter().any(|row| row.open.as_ref() == Some(action)))
            || matches!(&self.capacity, CapacityPanel::Known { rows, .. }
                if rows.iter().any(|row| row.open.as_ref() == Some(action)))
    }

    /// Whether the Warning row `key` still links to `open`.
    pub(in crate::ui) fn links_warning(&self, key: &str, open: &OpenObject) -> bool {
        matches!(&self.warnings, WarningsPanel::Rows { rows, .. }
            if rows.iter().any(|row| row.key == key && row.open.as_ref() == Some(open)))
    }

    /// Whether `action` is one of the inventory's links. An unread count draws none.
    pub(in crate::ui) fn links_view(&self, action: &OpenView) -> bool {
        self.inventory
            .counts
            .iter()
            .any(|count| count.count.is_some() && count.open == *action)
    }
}

fn status(availability: &Availability, snapshot: &TelemetrySnapshot) -> DashboardStatus {
    match availability {
        Availability::Starting => DashboardStatus::Starting,
        Availability::Checked => DashboardStatus::Checked,
        Availability::Partial => {
            let missing: Vec<String> = snapshot
                .kinds
                .iter()
                .filter_map(|(kind, check)| {
                    Some(format!("{} ({})", kind_label(*kind), check_label(check)?))
                })
                .collect();
            DashboardStatus::Partial(format!(
                "Not everything could be checked: {}.",
                missing.join(", ")
            ))
        }
        Availability::CannotBeChecked(failure) => DashboardStatus::CannotBeChecked(match failure {
            Some(failure) => format!(
                "This cluster cannot be checked: {}.",
                failure_label(failure)
            ),
            None => "This cluster cannot be checked.".to_owned(),
        }),
    }
}

const fn kind_label(kind: WatchedKind) -> &'static str {
    match kind {
        WatchedKind::Pods => "Pods",
        WatchedKind::Nodes => "Nodes",
        WatchedKind::Jobs => "Jobs",
        WatchedKind::Deployments => "Deployments",
        WatchedKind::StatefulSets => "StatefulSets",
        WatchedKind::DaemonSets => "DaemonSets",
        WatchedKind::ReplicaSets => "ReplicaSets",
        WatchedKind::HorizontalPodAutoscalers => "HorizontalPodAutoscalers",
        WatchedKind::ScaledObjects => "ScaledObjects",
        WatchedKind::NodePools => "NodePools",
        WatchedKind::NodeClaims => "NodeClaims",
        WatchedKind::ExternalSecrets => "ExternalSecrets",
        WatchedKind::ClusterExternalSecrets => "ClusterExternalSecrets",
        WatchedKind::SecretStores => "SecretStores",
        WatchedKind::ClusterSecretStores => "ClusterSecretStores",
        WatchedKind::HelmSecrets => "Helm release Secrets",
        WatchedKind::ArgoApplications => "Argo CD Applications",
        WatchedKind::FluxKustomizations => "Flux Kustomizations",
        WatchedKind::FluxHelmReleases => "Flux HelmReleases",
        WatchedKind::HelmConfigMaps => "Helm release ConfigMaps",
    }
}

/// Why a kind is not current, or `None` if it is.
fn check_label(check: &KindCheck) -> Option<String> {
    match kind_missing(check)? {
        Missing::Loading => Some("still loading".to_owned()),
        Missing::Because(why) => Some(why),
    }
}

/// Why `kind` could not be read, naming it, as part of a sentence: `None` when it is current.
pub(in crate::ui) fn kind_unread(kind: WatchedKind, check: &KindCheck) -> Option<String> {
    let label = kind_label(kind);
    Some(match check {
        KindCheck::Current => return None,
        KindCheck::Starting => format!("{label} are still loading"),
        KindCheck::TooLarge => format!("too many {label} to check"),
        KindCheck::Failed(failure) if failure.cause == FailureCause::Forbidden => {
            format!("no permission to list and watch {label}")
        }
        KindCheck::Failed(failure) => {
            format!("{label} could not be read: {}", failure_label(failure))
        }
    })
}

/// Why nothing of a cluster could be read, as part of a sentence, where that is known.
pub(in crate::ui) fn cluster_unread(availability: &Availability) -> Option<String> {
    match availability {
        Availability::Starting => Some("still loading".to_owned()),
        Availability::CannotBeChecked(failure) => failure.as_ref().map(failure_label),
        Availability::Checked | Availability::Partial => None,
    }
}

fn kind_missing(check: &KindCheck) -> Option<Missing> {
    match check {
        KindCheck::Current => None,
        KindCheck::Starting => Some(Missing::Loading),
        KindCheck::TooLarge => Some(Missing::Because("too many objects".to_owned())),
        KindCheck::Failed(failure) => Some(Missing::Because(failure_label(failure))),
    }
}

fn failure_label(failure: &CheckFailure) -> String {
    match failure.cause {
        FailureCause::LoginFailed => "login failed".to_owned(),
        FailureCause::Forbidden => "no permission".to_owned(),
        FailureCause::NotServed => "not served by this cluster".to_owned(),
        FailureCause::Failed => failure.detail.to_string(),
    }
}

const fn category_label(category: ProblemCategory) -> &'static str {
    match category {
        ProblemCategory::FailingPods => "Failing pods",
        ProblemCategory::NotReadyNodes => "Nodes not ready",
        ProblemCategory::WarningEvents => "Warning events · 1 h",
        ProblemCategory::PendingClaims => "Pending claims",
        ProblemCategory::FailedJobs => "Failed jobs",
        ProblemCategory::ShortWorkloads => "Short workloads",
        ProblemCategory::Hpas => "HPA problems",
        ProblemCategory::Keda => "KEDA problems",
        ProblemCategory::Karpenter => "Karpenter problems",
        ProblemCategory::ExternalSecrets => "External Secrets problems",
        ProblemCategory::ArgoApplications => "Argo CD Applications",
        ProblemCategory::FluxKustomizations => "Flux Kustomizations",
        ProblemCategory::FluxHelmReleases => "Flux HelmReleases",
        ProblemCategory::HelmReleases => "Helm release problems",
    }
}

fn tile(category: ProblemCategory, input: &DashboardInput<'_>) -> ProblemTile {
    let result = tile_count(category, input);
    let count = result.as_ref().ok().copied();
    let level = match (category.threshold(), count) {
        (Some(metric), _) => input.thresholds.evaluate(metric, count.map(u64::from)),
        (None, None) => ThresholdLevel::Unknown,
        (None, Some(0)) => ThresholdLevel::Healthy,
        (None, Some(_)) => ThresholdLevel::Warning,
    };
    ProblemTile {
        category,
        label: category_label(category),
        count,
        missing: result.err().unwrap_or(Missing::Loading),
        level,
    }
}

/// The count of `category`. The telemetry feed does not watch events or claims, so those depend
/// only on the caller's own reads. Every other count needs a readable feed.
fn tile_count(category: ProblemCategory, input: &DashboardInput<'_>) -> Result<u32, Missing> {
    let snapshot = input.snapshot;
    match category {
        ProblemCategory::WarningEvents => input
            .warning_events
            .map(|events| count_recent_warnings(events, input.now))
            .ok_or_else(|| input.events_missing.clone()),
        ProblemCategory::PendingClaims => input
            .pending_claims
            .map(count_pending_claims)
            .ok_or_else(|| input.claims_missing.clone()),
        _ => {
            readable(snapshot, category)?;
            snapshot
                .counts
                .get(category)
                .ok_or_else(|| missing_count(snapshot, category))
        }
    }
}

/// Whether the cluster can be read for `category`. When it cannot, the reason is the one of the
/// kinds this count needs, so a tile never names another kind's failure. Only when none of its
/// own kinds failed does it fall back to the cluster-wide reason.
fn readable(snapshot: &TelemetrySnapshot, category: ProblemCategory) -> Result<(), Missing> {
    readable_kinds(snapshot, category_kinds(category))
}

/// [`readable`] for the count of `kinds`.
fn readable_kinds(snapshot: &TelemetrySnapshot, kinds: &[WatchedKind]) -> Result<(), Missing> {
    match &snapshot.availability {
        Availability::Checked | Availability::Partial => Ok(()),
        Availability::Starting => Err(Missing::Loading),
        Availability::CannotBeChecked(failure) => {
            Err(own_failure(snapshot, kinds).unwrap_or_else(|| {
                Missing::Because(
                    failure
                        .as_ref()
                        .map_or_else(|| "cluster unavailable".to_owned(), failure_label),
                )
            }))
        }
    }
}

/// The failure of the first of `kinds` that has one of its own.
fn own_failure(snapshot: &TelemetrySnapshot, kinds: &[WatchedKind]) -> Option<Missing> {
    kinds
        .iter()
        .find_map(|&kind| match kind_missing(snapshot.kind(kind)) {
            Some(missing @ Missing::Because(_)) => Some(missing),
            _ => None,
        })
}

/// The kinds `category` counts.
fn category_kinds(category: ProblemCategory) -> &'static [WatchedKind] {
    use WatchedKind::*;
    match category {
        ProblemCategory::FailingPods => &[Pods],
        ProblemCategory::NotReadyNodes => &[Nodes],
        ProblemCategory::FailedJobs => &[Jobs],
        ProblemCategory::ShortWorkloads => &[Deployments, StatefulSets, DaemonSets],
        ProblemCategory::Hpas => &[HorizontalPodAutoscalers],
        ProblemCategory::Keda => &[ScaledObjects, HorizontalPodAutoscalers],
        ProblemCategory::Karpenter => &[NodePools, NodeClaims],
        ProblemCategory::ExternalSecrets => &[
            ExternalSecrets,
            ClusterExternalSecrets,
            SecretStores,
            ClusterSecretStores,
        ],
        ProblemCategory::ArgoApplications => &[ArgoApplications],
        ProblemCategory::FluxKustomizations => &[FluxKustomizations],
        ProblemCategory::FluxHelmReleases => &[FluxHelmReleases],
        ProblemCategory::HelmReleases => &[HelmSecrets, HelmConfigMaps],
        ProblemCategory::WarningEvents | ProblemCategory::PendingClaims => &[],
    }
}

/// Which input kept this category from being counted on a readable snapshot.
fn missing_count(snapshot: &TelemetrySnapshot, category: ProblemCategory) -> Missing {
    for &kind in category_kinds(category) {
        let check = snapshot.kind(kind);
        if !check.known(kind)
            && let Some(missing) = kind_missing(check)
        {
            return missing;
        }
    }
    Missing::Because("some objects could not be verified".to_owned())
}

/// The cluster total of the newest poll that produced a sample, or `None` if that poll could not
/// total every node.
fn latest_poll_total(input: &DashboardInput<'_>, resource: TrendResource) -> Option<u64> {
    input
        .trends
        .newest_sample(&input.snapshot.cluster, TrendScope::Total, resource)
}

/// The whole percent of allocatable used by the same sample the tile displays.
fn used_percent(used: u64, whole: Option<u64>) -> Option<u64> {
    let percent = (u128::from(used) * 100).checked_div(u128::from(whole?))?;
    Some(u64::try_from(percent).unwrap_or(u64::MAX))
}

/// Whether the cluster's history holds a sample of `resource` in the newest steps that may hold
/// the current value.
fn recent_sample(samples: &[Option<u64>]) -> bool {
    samples
        .iter()
        .rev()
        .take(CURRENT_VALUE_STEPS)
        .any(Option::is_some)
}

/// The cluster's total of `resource` at each step up to `input.now`, oldest first.
fn total_samples(input: &DashboardInput<'_>, resource: TrendResource) -> Vec<Option<u64>> {
    input
        .trends
        .series(
            &input.snapshot.cluster,
            TrendScope::Total,
            resource,
            input.now,
        )
        .map(Iterator::collect)
        .unwrap_or_default()
}

fn metrics(input: &DashboardInput<'_>) -> MetricsPanel {
    let notice = match &input.snapshot.metrics {
        // A feed that has not polled yet, such as one taking over from an earlier feed of the
        // cluster, still has that feed's recent samples in the cluster's history: those show
        // until its own poll ends, so a card that had a sample never goes back to waiting.
        // A poll that failed or returned no nodes since that sample leaves nothing to show.
        MetricsCheck::Waiting
            if !input.trends.newest_poll_sampled(&input.snapshot.cluster)
                || (!recent_sample(&total_samples(input, TrendResource::Cpu))
                    && !recent_sample(&total_samples(input, TrendResource::Memory))) =>
        {
            return MetricsPanel::Waiting;
        }
        MetricsCheck::Waiting => None,
        MetricsCheck::Unavailable(MetricsError::NotInstalled) => {
            return MetricsPanel::NotInstalled {
                install_command: install_command(&input.snapshot.cluster),
            };
        }
        MetricsCheck::Current { .. } => None,
        MetricsCheck::Unavailable(MetricsError::Forbidden(_)) => {
            Some("CPU and memory cannot be checked: no permission to read metrics.".to_owned())
        }
        MetricsCheck::Unavailable(MetricsError::Failed(detail)) => {
            Some(format!("CPU and memory cannot be checked: {detail}"))
        }
    };
    let allocatable = input
        .snapshot
        .capacity
        .as_ref()
        .map(|capacity| capacity.allocatable())
        .unwrap_or_default();
    let (cpu_whole, cpu_changed) = sample_capacity(
        input,
        TrendResource::Cpu,
        allocatable.cpu.map(|cpu| cpu.nanos()),
    );
    let (memory_whole, memory_changed) = sample_capacity(
        input,
        TrendResource::Memory,
        allocatable.memory.map(|memory| memory.bytes()),
    );
    let cpu = metric_tile(
        input,
        "CPU",
        TrendResource::Cpu,
        ThresholdMetric::CpuPercent,
        cpu_whole,
        format_cpu,
    );
    let memory = metric_tile(
        input,
        "Memory",
        TrendResource::Memory,
        ThresholdMetric::MemoryPercent,
        memory_whole,
        format_memory,
    );
    let notice = notice
        .or_else(|| usage_notice(input.snapshot, &cpu, &memory, cpu_changed || memory_changed));
    MetricsPanel::Tiles {
        cpu,
        memory,
        notice,
    }
}

/// The allocatable total to judge the newest poll's total of `resource` against: `whole` if the
/// nodes the poll reported are the nodes the capacity counts, otherwise `None` and `true`. A node
/// added or removed since the poll would otherwise give a usage and a capacity of different
/// clusters, and a percentage of neither.
fn sample_capacity(
    input: &DashboardInput<'_>,
    resource: TrendResource,
    whole: Option<u64>,
) -> (Option<u64>, bool) {
    let (Some(capacity), Some(total)) = (
        input.snapshot.capacity.as_ref(),
        latest_poll_total(input, resource),
    ) else {
        return (whole, false);
    };
    let polled = capacity.nodes.iter().try_fold(0u64, |sum, node| {
        let used = input.trends.newest_sample(
            &input.snapshot.cluster,
            TrendScope::Node(&node.name),
            resource,
        )?;
        sum.checked_add(used)
    });
    if polled == Some(total) {
        (whole, false)
    } else {
        (None, true)
    }
}

/// Why a current usage comparison is missing after a successful poll.
fn usage_notice(
    snapshot: &TelemetrySnapshot,
    cpu: &MetricTile,
    memory: &MetricTile,
    nodes_changed: bool,
) -> Option<String> {
    // Without the node list there is no allocatable amount, whatever the metrics say.
    let nodes_missing = kind_missing(snapshot.kind(WatchedKind::Nodes));
    let nodes = match &nodes_missing {
        Some(Missing::Because(why)) => Some(format!("Cannot list nodes: {why}.")),
        _ => None,
    };
    if cpu.value.is_none() || memory.value.is_none() {
        return Some(nodes.unwrap_or_else(|| {
            match snapshot.metrics {
                MetricsCheck::Current { nodes: 0 } => "No node metrics were returned.",
                _ => "Waiting for fresh metrics from all nodes.",
            }
            .to_owned()
        }));
    }
    let missing = match (cpu.level, memory.level) {
        (ThresholdLevel::Unknown, ThresholdLevel::Unknown) => "CPU and memory",
        (ThresholdLevel::Unknown, _) => "CPU",
        (_, ThresholdLevel::Unknown) => "memory",
        _ => return None,
    };
    if let Some(nodes) = nodes {
        return Some(format!(
            "Thresholds for {missing} need the node list. {nodes}"
        ));
    }
    if nodes_missing == Some(Missing::Loading) {
        return Some(format!("Thresholds for {missing} wait for the node list."));
    }
    if nodes_changed {
        return Some(format!(
            "Thresholds for {missing} wait for the next sample: the nodes changed since it was taken."
        ));
    }
    Some(format!(
        "Thresholds need a nonzero allocatable amount for {missing}."
    ))
}

fn metric_tile(
    input: &DashboardInput<'_>,
    label: &'static str,
    resource: TrendResource,
    metric: ThresholdMetric,
    whole: Option<u64>,
    format: fn(u64) -> String,
) -> MetricTile {
    // An empty answer records nothing in the trend, so only the poll's own node count shows it.
    // Before a feed's first poll, the history's recent sample stands for it.
    let current = match input.snapshot.metrics {
        MetricsCheck::Current { nodes } => nodes > 0,
        MetricsCheck::Waiting => true,
        MetricsCheck::Unavailable(_) => false,
    };
    let samples = total_samples(input, resource);
    let times: Vec<Option<Timestamp>> = input
        .trends
        .sample_times(&input.snapshot.cluster, input.now)
        .map(Iterator::collect)
        .unwrap_or_default();
    let recent = recent_sample(&samples);
    let value = (current && recent)
        .then(|| latest_poll_total(input, resource))
        .flatten();
    let used_percent = value.and_then(|used| used_percent(used, whole));
    let threshold_percent = input.thresholds.get(metric);
    let threshold = whole
        .filter(|&whole| whole > 0)
        .map(|whole| (u128::from(whole) * u128::from(threshold_percent) / 100) as u64);
    MetricTile {
        label,
        kept_steps: input.trends.window(),
        threshold_percent,
        threshold,
        value: value.map(format),
        used_percent,
        level: input.thresholds.evaluate(metric, used_percent),
        shape: Arc::new(SparklineShape::new(
            samples,
            times,
            input.now,
            POLL_INTERVAL,
            format,
        )),
    }
}

use super::list_usage::{cpu_amount as format_cpu, memory_amount as format_memory};

fn warnings(input: &DashboardInput<'_>, scope: &OpenScope) -> WarningsPanel {
    let snapshot = input.snapshot;
    let rollouts = readable_kinds(snapshot, &[WatchedKind::Deployments]).and_then(|()| {
        match kind_missing(snapshot.kind(WatchedKind::Deployments)) {
            Some(missing) => Err(missing),
            None => Ok(snapshot.rollouts.as_ref()),
        }
    });
    let (notice, loading) = match (input.warning_events, &rollouts) {
        (None, Err(rollouts)) => {
            return WarningsPanel::Unavailable(both_missing(&input.events_missing, rollouts));
        }
        (None, Ok(_)) => (
            Some(input.events_missing.activity_note("Warning events")),
            input.events_missing.is_loading(),
        ),
        (Some(_), Err(missing)) => (
            Some(missing.activity_note("Deployment rollouts")),
            missing.is_loading(),
        ),
        (Some(_), Ok(_)) => (None, false),
    };
    let recent = input
        .warning_events
        .unwrap_or_default()
        .iter()
        .filter(|event| event.type_.as_deref() == Some("Warning"))
        .filter_map(|event| Some((last_seen(event)?, event)))
        .filter(|(seen, _)| input.now.duration_since(*seen) < WARNING_EVENT_WINDOW);
    let rollouts = rollouts
        .unwrap_or_default()
        .iter()
        .map(|rollout| (rollout.at.unwrap_or(input.now), rollout))
        .filter(|(at, rollout)| {
            rollout.state != RolloutState::Complete
                || input.now.duration_since(*at) < COMPLETE_WINDOW
        })
        .map(|(at, rollout)| Entry::Rollout(at, rollout));
    let mut entries: Vec<_> = by_object(recent).into_iter().chain(rollouts).collect();
    let total = entries.len();
    // Newest first; entries at the same time keep a stable order by what they name.
    entries.sort_by_cached_key(Entry::order);
    // A rollout under way or stalled may be what the warnings are about, so warnings never push
    // it out of the list.
    let live = entries.iter().filter(|entry| entry.is_live()).count();
    let mut others = MAX_WARNING_ROWS.saturating_sub(live);
    // However many rollouts are under way, some rows stay for the rest.
    others = others.max(WARNING_ROWS_BESIDE_ROLLOUTS.min(entries.len() - live));
    let mut rollouts_shown = MAX_WARNING_ROWS - others.min(MAX_WARNING_ROWS);
    entries.retain(|entry| {
        let room = if entry.is_live() {
            &mut rollouts_shown
        } else {
            &mut others
        };
        let kept = *room > 0;
        *room = room.saturating_sub(1);
        kept
    });
    let mut keys = HashSet::new();
    let rows = entries
        .into_iter()
        .take(MAX_WARNING_ROWS)
        .map(|entry| match entry {
            Entry::Events(events) => object_row(&events, &mut keys, input.now, scope),
            Entry::Rollout(at, rollout) => {
                let key = unique_key(rollout_key(rollout), &mut keys);
                rollout_row(rollout, key, at, input.now, scope)
            }
        })
        .collect();
    WarningsPanel::Rows {
        rows,
        total,
        notice,
        loading,
    }
}

/// Why neither the Warning events nor the Deployment rollouts can be shown. The rollouts' reason
/// is added when it is not just that they are still loading, so neither hides the other.
fn both_missing(events: &Missing, rollouts: &Missing) -> Missing {
    match (events, rollouts) {
        (events, rollouts) if events == rollouts => events.clone(),
        (Missing::Because(events), Missing::Because(rollouts)) => Missing::Because(format!(
            "{events}. Deployment rollouts cannot be checked: {rollouts}"
        )),
        (Missing::Loading, Missing::Because(rollouts)) => Missing::Because(format!(
            "still loading. Deployment rollouts cannot be checked: {rollouts}"
        )),
        _ => events.clone(),
    }
}

/// The sort key of an [`Entry`]: newest first, then by namespace, name and reason or state.
type EntryOrder = (
    Reverse<Timestamp>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The Warning events of each object together, newest first. An event that names no object is
/// its own.
fn by_object<'a>(events: impl Iterator<Item = (Timestamp, &'a KubeEvent)>) -> Vec<Entry<'a>> {
    let mut entries: Vec<Vec<(Timestamp, &KubeEvent)>> = Vec::new();
    let mut at = std::collections::HashMap::new();
    for (seen, event) in events {
        let object = &event.involved_object;
        let index = match &object.name {
            Some(name) => *at
                .entry((&object.kind, &object.namespace, name, &object.uid))
                .or_insert(entries.len()),
            None => entries.len(),
        };
        if index == entries.len() {
            entries.push(Vec::new());
        }
        entries[index].push((seen, event));
    }
    for events in &mut entries {
        events.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.reason.cmp(&b.1.reason)));
    }
    entries.into_iter().map(Entry::Events).collect()
}

/// One row of an object's `events`, newest first: the latest reason and message, and how often
/// all of them happened.
fn object_row(
    events: &[(Timestamp, &KubeEvent)],
    keys: &mut HashSet<String>,
    now: Timestamp,
    scope: &OpenScope,
) -> WarningRow {
    let (seen, latest) = events[0];
    // The row is its object, so its key holds as events arrive and age out.
    let object = &latest.involved_object;
    let key = match &object.name {
        Some(name) => unique_key(
            format!(
                "object-{}/{}/{}/{}/{}",
                scope.server.as_deref().unwrap_or_default(),
                object.kind.as_deref().unwrap_or_default(),
                object.namespace.as_deref().unwrap_or_default(),
                name,
                object.uid.as_deref().unwrap_or_default(),
            ),
            keys,
        ),
        None => warning_key(latest, keys),
    };
    let mut row = warning_row(latest, key, seen, now, scope);
    let others: HashSet<_> = events
        .iter()
        .map(|(_, event)| &event.reason)
        .filter(|reason| **reason != latest.reason)
        .collect();
    if !others.is_empty() {
        row.reason = format!("{} +{}", row.reason, others.len());
    }
    row.occurrences = events
        .iter()
        .map(|(_, event)| occurrences(event))
        .fold(0, u32::saturating_add);
    row
}

/// How many times `event` happened.
fn occurrences(event: &KubeEvent) -> u32 {
    event
        .series
        .as_ref()
        .and_then(|series| series.count)
        .or(event.count)
        .and_then(|count| u32::try_from(count).ok())
        .unwrap_or(1)
        .max(1)
}

/// One line of the activity feed, before it is drawn.
enum Entry<'a> {
    /// The Warning events of one object, newest first, never empty.
    Events(Vec<(Timestamp, &'a KubeEvent)>),
    Rollout(Timestamp, &'a Rollout),
}

impl Entry<'_> {
    fn is_live(&self) -> bool {
        matches!(self, Entry::Rollout(_, rollout) if rollout.state != RolloutState::Complete)
    }

    fn order(&self) -> EntryOrder {
        match self {
            Entry::Events(events) => (
                Reverse(events[0].0),
                events[0].1.involved_object.namespace.clone(),
                events[0].1.involved_object.name.clone(),
                events[0].1.reason.clone(),
            ),
            Entry::Rollout(at, rollout) => (
                Reverse(*at),
                Some(rollout.namespace.clone()),
                Some(rollout.name.clone()),
                Some(rollout.state.label().to_owned()),
            ),
        }
    }
}

/// What names `rollout` among the rows: its Deployment, not its state, so one rollout stays one
/// row as it moves on.
fn rollout_key(rollout: &Rollout) -> String {
    match &rollout.uid {
        Some(uid) => format!("rollout-{uid}"),
        None => format!("rollout-{}/{}", rollout.namespace, rollout.name),
    }
}

fn rollout_row(
    rollout: &Rollout,
    key: String,
    at: Timestamp,
    now: Timestamp,
    scope: &OpenScope,
) -> WarningRow {
    let name = if rollout.namespace.is_empty() {
        cleaned(&rollout.name)
    } else {
        format!("{}/{}", cleaned(&rollout.namespace), cleaned(&rollout.name))
    };
    WarningRow {
        age: age(now, at),
        reason: rollout.state.label().to_owned(),
        object: format!("Deployment {name}"),
        message: cleaned(&rollout.summary()),
        occurrences: 1,
        open: Some(OpenObject {
            kind: "Deployment.apps".to_owned(),
            namespace: Some(rollout.namespace.clone()).filter(|n| !n.is_empty()),
            name: rollout.name.clone(),
            cluster: Some(scope.cluster.clone()),
            server: scope.server.clone(),
        }),
        object_uid: rollout.uid.clone(),
        key,
        rollout: Some(rollout.state),
    }
}

/// The link to the object `event` names. The kind is pinned to the event's API group, so a
/// same-named kind of another group never opens in its place.
fn warning_target(event: &KubeEvent, scope: &OpenScope) -> Option<OpenObject> {
    let object = &event.involved_object;
    let kind = object
        .kind
        .as_deref()
        .filter(|kind| !kind.is_empty() && kind.chars().all(|c| c.is_ascii_alphanumeric()))?;
    let name = object
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())?;
    let api_version = object.api_version.as_deref().filter(|version| {
        !version.is_empty()
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '/'))
    })?;
    // `Pod.v1` is the core kind, `Deployment.apps` a group's at whichever version it serves.
    let qualifier = api_version
        .split_once('/')
        .map_or(api_version, |(group, _)| group);
    Some(OpenObject {
        kind: format!("{kind}.{qualifier}"),
        namespace: object.namespace.clone().filter(|n| !n.is_empty()),
        name: name.to_owned(),
        cluster: Some(scope.cluster.clone()),
        server: scope.server.clone(),
    })
}

/// The event's UID, or what names it without one. Made unique, since rows are keyed by it.
fn warning_key(event: &KubeEvent, taken: &mut HashSet<String>) -> String {
    let object = &event.involved_object;
    let base = event
        .metadata
        .uid
        .clone()
        .filter(|uid| !uid.is_empty())
        .unwrap_or_else(|| {
            format!(
                "{}/{}/{}/{}",
                object.namespace.as_deref().unwrap_or_default(),
                object.name.as_deref().unwrap_or_default(),
                object.uid.as_deref().unwrap_or_default(),
                event.reason.as_deref().unwrap_or_default(),
            )
        });
    unique_key(base, taken)
}

/// `base`, or `base` with a copy number if a row has it already: rows are keyed by it.
fn unique_key(base: String, taken: &mut HashSet<String>) -> String {
    let mut key = base.clone();
    let mut copy = 1;
    while !taken.insert(key.clone()) {
        copy += 1;
        key = format!("{base}#{copy}");
    }
    key
}

/// The UID the event gives its object. The kubelet reports a Node under its name in place of a
/// UID, which identifies nothing.
fn warning_object_uid(event: &KubeEvent) -> Option<String> {
    let object = &event.involved_object;
    object.uid.clone().filter(|uid| {
        !uid.is_empty()
            && !(object.kind.as_deref() == Some("Node") && object.name.as_deref() == Some(uid))
    })
}

fn warning_row(
    event: &KubeEvent,
    key: String,
    seen: Timestamp,
    now: Timestamp,
    scope: &OpenScope,
) -> WarningRow {
    let open = warning_target(event, scope);
    let object = &event.involved_object;
    let name = match (&object.namespace, &object.name) {
        (Some(namespace), Some(name)) if !namespace.is_empty() => {
            format!("{}/{}", cleaned(namespace), cleaned(name))
        }
        (_, Some(name)) => cleaned(name),
        _ => NO_VALUE.to_owned(),
    };
    let object = match &object.kind {
        Some(kind) => format!("{} {name}", cleaned(kind)),
        None => name,
    };
    WarningRow {
        age: age(now, seen),
        reason: event.reason.as_deref().map_or_else(String::new, cleaned),
        object,
        message: event.message.as_deref().map_or_else(String::new, cleaned),
        occurrences: occurrences(event),
        open,
        object_uid: warning_object_uid(event),
        key,
        rollout: None,
    }
}

/// The latest time `event` records, as the core's warning count reads it.
fn last_seen(event: &KubeEvent) -> Option<Timestamp> {
    let series = event.series.as_ref();
    [
        series
            .and_then(|s| s.last_observed_time.as_ref())
            .map(|t| t.0),
        event.last_timestamp.as_ref().map(|t| t.0),
        event.event_time.as_ref().map(|t| t.0),
        event.metadata.creation_timestamp.as_ref().map(|t| t.0),
    ]
    .into_iter()
    .flatten()
    .max()
}

/// How long ago `seen` was. A time ahead of `now` (clock skew) reads as now.
fn age(now: Timestamp, seen: Timestamp) -> String {
    let seconds = now.duration_since(seen).as_secs();
    match seconds {
        ..=0 => "now".to_owned(),
        1..60 => format!("{seconds}s"),
        _ => format!("{}m", seconds / 60),
    }
}

/// `text` from the cluster, safe to draw on one line: control and invisible characters (which
/// could break a row or reorder its text) become spaces, and its length is bounded.
fn cleaned(text: &str) -> String {
    let mut chars = text.chars();
    let mut out: String = chars
        .by_ref()
        .take(MAX_MESSAGE_CHARS)
        .map(|c| {
            if c.is_control() || is_invisible(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// Draws a [`DashboardModel`].
pub struct DashboardView {
    range: HistoryRange,
    /// Every problem row is shown, and not only the top ones.
    problems_expanded: bool,
    /// Every node row is shown, and not only the most allocated ones.
    nodes_expanded: bool,
    model: DashboardModel,
    row_focus: row_focus::RowFocus,
    /// The focus of the button that copies the install command.
    install_focus: FocusHandle,
    /// The install command is to be brought into view and focused once it is drawn.
    to_install: bool,
    /// The objects behind each tile, read together with `model`.
    lists: ProblemLists,
    focus: FocusHandle,
    scroll: ScrollHandle,
    blocks: RevealBlocks,
    /// Keeps the model current while the view is open.
    feed: feed::Feed,
}

impl EventEmitter<DashboardEvent> for DashboardView {}

impl DashboardView {
    pub fn new(model: DashboardModel, cx: &mut Context<Self>) -> Self {
        Self {
            model,
            range: HistoryRange::default(),
            problems_expanded: false,
            nodes_expanded: false,
            row_focus: Default::default(),
            install_focus: cx.focus_handle(),
            to_install: false,
            lists: ProblemLists::new(),
            focus: cx.focus_handle(),
            blocks: RevealBlocks::default(),
            scroll: ScrollHandle::new(),
            feed: feed::Feed::default(),
        }
    }

    /// The registered actions of an open dashboard, for [`Bind`].
    pub fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<OpenProblemList>(Self::open_list)
            .bind::<OpenShortWorkloads>(Self::open_short_workloads)
            .bind::<held::OpenHeldObjects>(Self::open_held)
            .bind::<SetHistoryRange>(|this, action, _, cx| {
                this.range = action.range;
                cx.emit(DashboardEvent::HistoryRangeChanged(action.range));
                cx.notify();
            })
            .bind::<ToggleOverviewProblems>(|this, _, _, cx| {
                this.problems_expanded = !this.problems_expanded;
                cx.notify();
            })
            .bind::<ToggleOverviewNodes>(|this, _, _, cx| {
                this.nodes_expanded = !this.nodes_expanded;
                cx.notify();
            })
            .bind::<CopyInstallCommand>(|this, _, _, cx| {
                cx.emit(match &this.model.metrics {
                    MetricsPanel::NotInstalled {
                        install_command: Some(command),
                    } => DashboardEvent::Copy(command.clone()),
                    MetricsPanel::NotInstalled { .. } => {
                        DashboardEvent::CannotOpen(INSTALL_NEEDS_RENAME.to_owned())
                    }
                    _ => DashboardEvent::CannotOpen(
                        "There is no install command: this cluster serves metrics, or has not \
                         said yet."
                            .to_owned(),
                    ),
                });
            })
            .bind::<FocusNextLink>(|this, _, window, cx| this.move_focus(true, window, cx))
            .bind::<FocusPreviousLink>(|this, _, window, cx| this.move_focus(false, window, cx))
    }

    fn move_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        cycle_focus_within(&self.focus, forward, window, cx);
        self.blocks.reveal_focused(&self.scroll, window, cx);
    }

    /// The objects behind `category`'s tile, as last read.
    pub fn problem_list(&self, category: ProblemCategory) -> Option<&ProblemList> {
        counted_list(&self.lists, category, None)
    }

    /// The short workloads of `kind`, as last read.
    pub fn short_workloads(&self, kind: &str) -> Option<&ProblemList> {
        counted_list(&self.lists, ProblemCategory::ShortWorkloads, Some(kind))
    }

    /// Shows `model` and the objects behind its tiles.
    pub fn set_data(&mut self, model: DashboardModel, lists: ProblemLists, cx: &mut Context<Self>) {
        self.lists = lists;
        self.set_model(model, cx);
    }

    /// Shows `model`, redrawing only if it differs.
    pub fn set_model(&mut self, mut model: DashboardModel, cx: &mut Context<Self>) {
        model.actions = model.actions.with_focus(&self.model.actions, cx);
        if self.model != model {
            self.row_focus.follow(&model, cx);
            self.model = model;
            cx.notify();
        }
    }

    /// A problem row's link: refused here if its feed has gone, else the workspace opens it.
    fn guard_object_link(&mut self, action: &OpenObject, _: &mut Window, cx: &mut Context<Self>) {
        if self.refuses_link(|model| model.links_object(action), cx) {
            self.refresh(cx);
        } else {
            cx.propagate();
        }
    }

    /// An inventory count's link, as [`Self::guard_object_link`].
    fn guard_view_link(&mut self, action: &OpenView, _: &mut Window, cx: &mut Context<Self>) {
        if self.refuses_link(|model| model.links_view(action), cx) {
            self.refresh(cx);
        } else {
            cx.propagate();
        }
    }

    /// Why no row may be acted on now, if none may: the same guard as a click on one.
    pub(in crate::ui) fn rows_off(&self, cx: &App) -> Option<&'static str> {
        self.model
            .actions_off
            .or_else(|| (!self.shows_current_feed(cx)).then_some(READING_AGAIN))
    }

    /// Record on a row: refused while the rows' actions are off.
    fn guard_record(&mut self, _: &RecordObject, _: &mut Window, cx: &mut Context<Self>) {
        match self.rows_off(cx) {
            Some(why) => cx.emit(DashboardEvent::CannotOpen(why.to_owned())),
            None => cx.propagate(),
        }
    }

    /// Brings the metrics-server install command into view, once it is known.
    pub(in crate::ui) fn show_install(&mut self, cx: &mut Context<Self>) {
        self.to_install = true;
        cx.notify();
    }

    /// The problem rows drawn, for their menu.
    pub(in crate::ui) fn actions(&self) -> &cross_cluster::CrossClusterProblems {
        &self.model.actions
    }

    #[cfg(test)]
    pub fn row_focus_for_test(&self, node: &str) -> Option<FocusHandle> {
        self.row_focus.of(row_focus::Section::Nodes, node)
    }

    #[cfg(test)]
    pub fn model(&self) -> &DashboardModel {
        &self.model
    }

    #[cfg(test)]
    pub fn history_range(&self) -> HistoryRange {
        self.range
    }

    /// A click may come from a frame older than the model, so the tile is checked again.
    fn open_list(&mut self, action: &OpenProblemList, _: &mut Window, cx: &mut Context<Self>) {
        if !self.shows_current_feed(cx) {
            self.refresh(cx);
            return;
        }
        let opens = self
            .model
            .tiles
            .iter()
            .any(|tile| tile.category == action.category && tile.opens_list());
        if opens {
            cx.emit(DashboardEvent::OpenFilteredList(action.category));
        }
    }

    /// The held objects of `kind`, as last read.
    pub fn held_list(&self, kind: &str) -> Option<ProblemList> {
        held::list(&self.model.held, kind)
    }

    fn open_held(
        &mut self,
        action: &held::OpenHeldObjects,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.shows_current_feed(cx) {
            self.refresh(cx);
            return;
        }
        if self.held_list(action.kind).is_some() {
            cx.emit(DashboardEvent::OpenHeldObjects(action.kind));
        }
    }

    fn open_short_workloads(
        &mut self,
        action: &OpenShortWorkloads,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.shows_current_feed(cx) {
            self.refresh(cx);
            return;
        }
        if self.short_workloads(action.kind).is_some() {
            cx.emit(DashboardEvent::OpenShortWorkloads(action.kind));
        }
    }
}

impl Focusable for DashboardView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for DashboardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame_drawn();
        self.row_focus.hand_over(&self.focus, window, cx);
        if self.to_install && matches!(self.model.metrics, MetricsPanel::NotInstalled { .. }) {
            self.to_install = false;
            window.focus(&self.install_focus, cx);
            let view = cx.weak_entity();
            // Once the frame with the focused button is drawn, it can be scrolled to.
            window.on_next_frame(move |window, cx| {
                let _ = view.update(cx, |view, cx| {
                    view.blocks.reveal_focused(&view.scroll, window, cx);
                    cx.notify();
                });
            });
        }
        let links = self.drawn_links(cx);
        let mut reveals = Reveals::new(&self.blocks, &self.scroll);
        let theme = cx.theme();
        let starting = self.model.status == DashboardStatus::Starting;
        v_flex()
            .id("dashboard")
            .relative()
            .key_context("Dashboard")
            .track_focus(&self.focus)
            .map(|el| Self::bind_actions(OnView::new(el, cx)).into_element())
            .on_action(cx.listener(Self::guard_object_link))
            .on_action(cx.listener(Self::guard_view_link))
            .on_action(cx.listener(Self::guard_record))
            .size_full()
            .min_w_0()
            .p_4()
            .gap_4()
            .bg(theme.background)
            .text_color(theme.foreground)
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(tiles::status_banner(&self.model.status, theme))
            .child(tiles::problem_tiles(
                &self.model.tiles,
                &self.lists,
                self.focus.clone(),
                theme,
                &mut reveals,
                cx,
            ))
            .children(held::section(
                &self.model.held,
                &self.focus,
                theme,
                &mut reveals,
                cx,
            ))
            .child(tiles::problems_section(
                &self.model,
                self.problems_expanded,
                &links,
                starting,
                theme,
                &mut reveals,
                cx,
            ))
            .child(tiles::warnings_section(
                &self.model.warnings,
                &self.row_focus,
                &links,
                theme,
                &mut reveals,
                cx,
            ))
            .child(tiles::capacity_section(
                &self.model.capacity,
                &self.model.unready,
                starting,
                theme,
            ))
            .child(tiles::metrics_section(
                &self.model.metrics,
                self.range,
                (self.focus.clone(), &self.install_focus),
                theme,
                &mut reveals,
                cx,
            ))
            .children(tiles::nodes_section(
                &self.model,
                &self.row_focus,
                self.nodes_expanded,
                &links,
                theme,
                &mut reveals,
                cx,
            ))
            .child(tiles::inventory_section(
                &self.model.inventory,
                &links,
                theme,
                &mut reveals,
                cx,
            ))
            .when(self.focus.is_focused(window), |el| {
                el.child(super::theme::pane_focus_ring(theme))
            })
            // Registered so automation can scroll the overview to a section below the fold.
            .test_support()
    }
}

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod tests;
