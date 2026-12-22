//! One cluster's dashboard card: status, problem counts with the lists they open, CPU and memory
//! with sparklines. The set dashboard draws one per member and the fleet home screen one per
//! watched cluster.
//!
//! A card is built from a cluster's telemetry feed alone ([`ClusterRead`] to [`ClusterCard`]) and
//! assumes no cluster set. It keeps the problems behind its counts for the shared problem list. Clicks
//! are not dispatched here: the caller passes [`CardActions`] that name the action for each [`CardTarget`]
//! clicked.

// module-tests: set_dashboard_tests.rs

use std::rc::Rc;
use std::sync::Arc;

use flint_core::KindId;
use flint_core::dashboard::{ProblemCategory, ProblemCounts};
use flint_core::problem_objects::{ProblemObject, SeverityCounts};
use flint_core::problems::{Problem, ProblemSeverity};
use flint_core::settings::ClusterTag;
use flint_core::telemetry::{Availability, ClusterTelemetry, VersionCheck};
use flint_core::thresholds::{ThresholdLevel, Thresholds};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use super::super::cluster_tag::tag_dot;
use super::super::registry;
use super::super::theme::severity_color;
use super::super::tooltip_text::cap_width;
use super::feed::{FeedId, ProblemLists, read};
use super::held::{self, HeldCount};
use super::sparkline::{SparklineShape, sparkline_keyboard};
use super::{
    DashboardStatus, HistoryRange, METRICS_WAITING, MetricTile, MetricsPanel, Missing,
    NO_METRICS_SERVER, NO_VALUE, ProblemTile, category_name, history_span,
};

/// [`ClusterCard::worry`], worst highest.
pub(in crate::ui) const WORRY_CRITICAL: u8 = 3;
pub(in crate::ui) const WORRY_WARNING: u8 = 2;
pub(in crate::ui) const WORRY_UNKNOWN: u8 = 1;
pub(in crate::ui) const WORRY_NONE: u8 = 0;

/// How a card's border says how bad it looks: the cluster cards on Home and in a set, and Home's
/// saved-set cards, all draw it from here (#1167).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum CardTone {
    /// A critical problem.
    Critical,
    /// A warning, a count not yet listed as a problem, or a CPU or memory threshold reached.
    Warning,
    Plain,
}

impl CardTone {
    /// The tone of a card whose worst is `worry` ([`ClusterCard::worry`]) and whose counts, CPU
    /// and memory are at `level`.
    pub(in crate::ui) fn of(worry: u8, level: ThresholdLevel) -> Self {
        if worry == WORRY_CRITICAL {
            CardTone::Critical
        } else if worry > WORRY_UNKNOWN || level == ThresholdLevel::Warning {
            CardTone::Warning
        } else {
            CardTone::Plain
        }
    }

    /// The worse of `self` and `other`.
    pub(in crate::ui) fn worse(self, other: Self) -> Self {
        let rank = |tone| match tone {
            CardTone::Critical => 2,
            CardTone::Warning => 1,
            CardTone::Plain => 0,
        };
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }

    pub(in crate::ui) fn border(self, theme: &Theme) -> Hsla {
        match self {
            CardTone::Critical => severity_color(Some(ProblemSeverity::Critical), theme),
            CardTone::Warning => severity_color(Some(ProblemSeverity::Warning), theme),
            CardTone::Plain => theme.border,
        }
    }

    /// `critical`, `warning` or `plain`, for the view state.
    #[cfg(any(test, feature = "automation"))]
    pub(in crate::ui) fn name(self) -> &'static str {
        match self {
            CardTone::Critical => "critical",
            CardTone::Warning => "warning",
            CardTone::Plain => "plain",
        }
    }
}

/// The width of a card.
pub(in crate::ui) const CARD_WIDTH: f32 = 300.;
const SPARKLINE_HEIGHT: f32 = 24.;

/// What a click on a card opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) enum CardTarget {
    /// The cluster itself: the card's name.
    Cluster,
    /// What a count counted.
    Problem {
        /// As [`super::held::COUNT_NAMES`] names it.
        category: &'static str,
        /// Which kind of short workload or held object, when the count covers several.
        kind: Option<String>,
    },
}

/// The action a click on the card of the named cluster performs, if the caller offers one. A link
/// is drawn only where the card may open something and an action is named; the click goes
/// through the action registry from the card's focus.
pub(in crate::ui) type CardActions =
    Rc<dyn Fn(&ClusterCard, CardTarget) -> Option<Box<dyn Action>>>;

/// The kind and label a problem list opens, as the navigation names them.
pub(in crate::ui) fn kind_entry(plural: &str) -> Option<(KindId, &'static str)> {
    let (group, plural, label) = match plural {
        "pods" => ("", "pods", "Pods"),
        "nodes" => ("", "nodes", "Nodes"),
        "events" => ("", "events", "Events"),
        "persistentvolumeclaims" => ("", "persistentvolumeclaims", "Persistent Volume Claims"),
        "jobs" => ("batch", "jobs", "Jobs"),
        "deployments" => ("apps", "deployments", "Deployments"),
        "statefulsets" => ("apps", "statefulsets", "Stateful Sets"),
        "daemonsets" => ("apps", "daemonsets", "Daemon Sets"),
        "horizontalpodautoscalers" => (
            "autoscaling",
            "horizontalpodautoscalers",
            "Horizontal Pod Autoscalers",
        ),
        // A custom resource, named as the navigation names it.
        "scaledobjects" => ("keda.sh", "scaledobjects", "ScaledObjects"),
        "nodepools.karpenter.sh" => ("karpenter.sh", "nodepools", "NodePools"),
        "nodeclaims.karpenter.sh" => ("karpenter.sh", "nodeclaims", "NodeClaims"),
        "applications.argoproj.io" => ("argoproj.io", "applications", "Argo CD Applications"),
        "kustomizations.kustomize.toolkit.fluxcd.io" => (
            "kustomize.toolkit.fluxcd.io",
            "kustomizations",
            "Flux Kustomizations",
        ),
        "helmreleases.helm.toolkit.fluxcd.io" => (
            "helm.toolkit.fluxcd.io",
            "helmreleases",
            "Flux HelmReleases",
        ),
        _ => {
            use flint_core::external_secrets::EsKind;
            let kind = EsKind::ALL
                .into_iter()
                .find(|kind| kind.qualified_plural() == plural)?;
            let label = match kind {
                EsKind::ExternalSecret => "ExternalSecrets",
                EsKind::ClusterExternalSecret => "ClusterExternalSecrets",
                EsKind::SecretStore => "SecretStores",
                EsKind::ClusterSecretStore => "ClusterSecretStores",
            };
            return Some((kind.id(), label));
        }
    };
    Some((KindId::new(group, plural), label))
}

/// Where a member stands on the dashboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardState {
    /// Every kind could be read.
    Live,
    /// Some kinds could not be read; the text names them.
    Partial(String),
    /// A feed should be running but has shown nothing yet.
    Waiting,
    /// Its feed cannot read the cluster now.
    Unavailable(String),
    /// An unreadable kubeconfig has paused the cluster.
    Paused(String),
    /// Moved, left out or needing sign-in: nothing of it may be read or opened.
    Blocked(String),
}

/// What the current feed has established, independent of the connection and metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) enum ReadPhase {
    Starting,
    TimedOut,
    Unavailable,
    Current,
}

impl ReadPhase {
    pub(in crate::ui) fn of_card(card: Option<&ClusterCard>) -> Self {
        Self::of(
            card.map(|card| &card.state),
            card.is_some_and(|card| card.carried),
        )
    }

    pub(in crate::ui) fn of(state: Option<&CardState>, carried: bool) -> Self {
        match state {
            _ if carried => Self::Starting,
            None | Some(CardState::Waiting) => Self::Starting,
            Some(CardState::Live | CardState::Partial(_)) => Self::Current,
            Some(_) => Self::Unavailable,
        }
    }

    pub(in crate::ui) fn timeout_state(self) -> Option<CardState> {
        (self == Self::TimedOut).then(|| CardState::Unavailable(super::START_FAILED.to_owned()))
    }

    pub(in crate::ui) fn warning(self) -> bool {
        matches!(self, Self::TimedOut | Self::Unavailable)
    }

    pub(in crate::ui) fn word(self) -> Option<&'static str> {
        match self {
            Self::Starting => Some("starting"),
            Self::Unavailable | Self::TimedOut => Some("unavailable"),
            Self::Current => None,
        }
    }
}

impl CardState {
    pub(in crate::ui) fn blocked(why: String, paused: bool) -> Self {
        if paused {
            Self::Paused(why)
        } else {
            Self::Blocked(why)
        }
    }

    /// Whether the card's counts are this member's current values.
    pub fn counts(&self) -> bool {
        matches!(self, Self::Live | Self::Partial(_))
    }

    /// Why the card has taken down its counts while it waits for a usable feed. Only the reason:
    /// each tile adds its own "cannot be checked", so the sentence of the card's note would say
    /// it twice.
    fn missing(&self) -> Missing {
        match self {
            Self::Blocked(why) | Self::Paused(why) => Missing::Because(reason_of(why, "")),
            Self::Unavailable(why) => {
                Missing::Because(reason_of(why, "This cluster cannot be checked"))
            }
            _ => Missing::Loading,
        }
    }

    /// The state in a few words, when there is something to say.
    pub fn note(&self) -> Option<String> {
        match self {
            Self::Live => None,
            Self::Partial(why)
            | Self::Unavailable(why)
            | Self::Blocked(why)
            | Self::Paused(why) => Some(why.clone()),
            Self::Waiting => Some(super::CHECKING_CLUSTER.to_owned()),
        }
    }
}

/// The reason in `sentence`: without a leading `lead` and its colon, and without the closing
/// full stop. Nothing left says only that the cluster is unavailable.
fn reason_of(sentence: &str, lead: &str) -> String {
    let rest = sentence.strip_prefix(lead).unwrap_or(sentence);
    let reason = rest.trim_start_matches(':').trim().trim_end_matches('.');
    if reason.is_empty() {
        "unavailable".to_owned()
    } else {
        reason.to_owned()
    }
}

/// One cluster, as the workspace found it just now.
pub struct ClusterRead {
    pub cluster: String,
    /// Its exact display name.
    pub shown: String,
    pub tag: Option<ClusterTag>,
    /// Why it may not be read, if so. Its feed is then not consulted.
    pub blocked: Option<CardState>,
    pub telemetry: Option<ClusterTelemetry>,
    pub server: String,
    /// The definition of its context on `server` as read, 0 when unknown.
    pub definition: u64,
    /// The fingerprint of its context's whole definition as read, 0 when unknown.
    pub fingerprint: u64,
    pub thresholds: Thresholds,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum MetricsNotice {
    Waiting,
    NotInstalled,
    Warning(String),
}

impl MetricsNotice {
    fn text(&self) -> &str {
        match self {
            Self::Waiting => METRICS_WAITING,
            Self::NotInstalled => NO_METRICS_SERVER,
            Self::Warning(text) => text,
        }
    }
}

/// One cluster's card.
#[derive(Clone, Debug, PartialEq)]
pub struct ClusterCard {
    pub cluster: String,
    pub shown: String,
    pub tag: Option<ClusterTag>,
    pub state: CardState,
    pub version: Option<String>,
    pub tiles: Vec<ProblemTile>,
    pub counts: ProblemCounts,
    pub(super) thresholds: Thresholds,
    /// Against this member's own thresholds.
    pub level: ThresholdLevel,
    pub cpu: Option<MetricTile>,
    pub memory: Option<MetricTile>,
    pub(super) metrics_notice: Option<MetricsNotice>,
    /// The kinds its short-workloads count opens. Empty while they cannot be told apart.
    pub short_kinds: Vec<&'static str>,
    /// The feed these values came from: a click is refused once another is running.
    pub feed: Option<FeedId>,
    /// Current problems after settling, from the same snapshot as the counts.
    pub problems: Option<Arc<[Problem]>>,
    /// How many more current problems suppressions hide from those and from the counts.
    pub suppressed: usize,
    /// The objects those problems are about, counted once, by worst severity: what the sidebar
    /// badge shows, and what cards are ordered by.
    pub badge: Option<SeverityCounts>,
    /// What is paused, held or protected on it. It ranks and colours nothing.
    pub held: Arc<flint_core::held::HeldObjects>,
    /// Its problems were judged in full: none of its kinds or alerts went unchecked or unverified.
    pub complete: bool,
    /// Values from an earlier feed, while the current one starts.
    pub carried: bool,
    pub server: String,
    /// The definition of its context on `server` as read, 0 when unknown.
    pub definition: u64,
    /// The fingerprint of its context's whole definition as read, 0 when unknown.
    pub fingerprint: u64,
}

impl ClusterCard {
    fn high_warning_rate(&self) -> bool {
        self.counts
            .level(ProblemCategory::WarningEvents, &self.thresholds)
            == ThresholdLevel::Warning
    }

    pub(super) fn note_color(&self, theme: &Theme) -> Hsla {
        if matches!(
            self.state,
            CardState::Live | CardState::Waiting | CardState::Paused(_)
        ) && !matches!(self.metrics_notice, Some(MetricsNotice::Warning(_)))
            && !self.high_warning_rate()
        {
            theme.muted_foreground
        } else {
            theme.warning
        }
    }

    pub(in crate::ui) fn note(&self) -> Option<String> {
        let metrics = self.metrics_notice.as_ref().map(MetricsNotice::text);
        let note = match (self.state.note(), metrics) {
            (Some(state), Some(metrics)) => Some(format!("{state} {metrics}")),
            (None, Some(metrics)) => Some(metrics.to_owned()),
            (state, None) => state,
        };
        // Its counts alone would read as an all-clear.
        let suppressed =
            (self.suppressed > 0).then(|| super::overview::suppressed_note(self.suppressed));
        let note = match (note, suppressed) {
            (Some(note), Some(suppressed)) => Some(format!("{note} {suppressed}")),
            (note, suppressed) => note.or(suppressed),
        };
        if self.high_warning_rate() {
            let reason = "High warning-event rate.";
            Some(match note {
                Some(note) => format!("{reason} {note}"),
                None => reason.to_owned(),
            })
        } else {
            note
        }
    }

    /// How its border is drawn: [`CardTone::of`] its worry and level.
    pub(in crate::ui) fn tone(&self) -> CardTone {
        CardTone::of(self.worry(), self.level)
    }

    /// A warning count turns red only for a critical problem in its own category.
    pub(in crate::ui) fn problem_color(&self, tile: &ProblemTile, theme: &Theme) -> Hsla {
        let problems = self.problems.as_deref().unwrap_or_default();
        if tile.level == ThresholdLevel::Warning
            && problems.iter().any(|problem| {
                let severity = problem.severity();
                severity == ProblemSeverity::Critical
                    && ProblemObject::of_subject(&problem.id.subject, severity).category()
                        == tile.category
            })
        {
            severity_color(Some(ProblemSeverity::Critical), theme)
        } else {
            level_color(tile.level, theme)
        }
    }

    /// How bad its cluster looks, for ordering worst first: the worst problem's severity (a
    /// critical one, a warning, or a count not yet listed as a problem), then a cluster whose
    /// problems can't be told (not read in full, or not read at all), then one read in full with
    /// none.
    pub(in crate::ui) fn worry(&self) -> u8 {
        let badge = self.badge.unwrap_or_default();
        if badge.critical > 0 {
            WORRY_CRITICAL
        } else if badge.warning > 0 || self.counts.problem_total(&self.thresholds) > 0 {
            WORRY_WARNING
        } else if self.checked_in_full() {
            WORRY_NONE
        } else {
            WORRY_UNKNOWN
        }
    }

    /// Counts `problems` into `badge` again, as a feed's pass would, for a card made by hand.
    #[cfg(test)]
    pub(in crate::ui) fn recount_badge(&mut self) {
        self.badge = self.problems.as_deref().map(|problems| {
            flint_core::problem_objects::ProblemObjects::from_problems(problems, &[]).badge()
        });
    }

    /// Whether every kind of its cluster was read and its problems judged in full.
    pub(in crate::ui) fn checked_in_full(&self) -> bool {
        !self.carried && self.state == CardState::Live && self.complete
    }

    /// How many objects have a problem, as its badge counts them.
    pub(in crate::ui) fn problem_count(&self) -> usize {
        self.badge.map_or(0, |badge| badge.total() as usize)
    }

    /// The card in one line, for accessibility and tests.
    pub fn description(&self) -> String {
        if !self.state.counts()
            && let Some(note) = self.note()
        {
            return format!("{}: {note}", self.shown);
        }
        let counts: Vec<String> = self
            .tiles
            .iter()
            .filter(|tile| !tile.hidden())
            .map(ProblemTile::description)
            .chain(held::description(&self.held))
            .collect();
        match self.note() {
            Some(note) => format!("{}: {note} {}", self.shown, counts.join(", ")),
            None => format!("{}: {}", self.shown, counts.join(", ")),
        }
    }

    /// Drops every value of the card, which now says `state`.
    pub(in crate::ui) fn take_down(&mut self, state: CardState) {
        self.state = state;
        for tile in &mut self.tiles {
            tile.count = None;
            tile.missing = self.state.missing();
            tile.level = ThresholdLevel::Unknown;
        }
        self.counts = ProblemCounts::from_fn(|_| None);
        self.level = ThresholdLevel::Unknown;
        self.cpu = None;
        self.memory = None;
        self.metrics_notice = None;
        self.version = None;
        self.short_kinds.clear();
        self.feed = None;
        self.problems = None;
        self.suppressed = 0;
        self.badge = None;
        self.held = Arc::default();
        self.complete = false;
        self.carried = false;
    }
}

/// What a card must say instead of its values while its feed is in `availability`, if anything.
/// A feed that lost its cluster keeps its id on the aged values it serves.
pub(in crate::ui) fn unreadable_state(availability: &Availability) -> Option<CardState> {
    match availability {
        Availability::Checked | Availability::Partial => None,
        Availability::Starting => Some(CardState::Waiting),
        Availability::CannotBeChecked(_) => Some(CardState::Unavailable(
            "This cluster cannot be checked.".to_owned(),
        )),
    }
}

fn state_of(read: &ClusterRead, status: &DashboardStatus) -> CardState {
    if let Some(why) = &read.blocked {
        return why.clone();
    }
    // Every admitted member runs a feed in either watch mode (#715).
    if read.telemetry.is_none() {
        return CardState::Waiting;
    }
    match status {
        DashboardStatus::Starting => CardState::Waiting,
        DashboardStatus::Checked => CardState::Live,
        DashboardStatus::Partial(why) => CardState::Partial(why.clone()),
        DashboardStatus::CannotBeChecked(why) => CardState::Unavailable(why.clone()),
    }
}

/// `snapshot`'s counted problems, shared rather than copied while none is settling.
pub(in crate::ui) fn counted_problems(
    snapshot: &flint_core::telemetry::TelemetrySnapshot,
) -> Arc<[Problem]> {
    if snapshot.settling.is_empty() {
        Arc::clone(&snapshot.problems)
    } else {
        snapshot.counted_problems().cloned().collect()
    }
}

fn short_kinds(lists: &ProblemLists) -> Vec<&'static str> {
    lists
        .get(&ProblemCategory::ShortWorkloads)
        .map_or_else(Vec::new, |lists| {
            lists.iter().map(|list| list.kind).collect()
        })
}

/// One cluster's card and its current problems.
pub(in crate::ui) fn card(member: ClusterRead, now: Timestamp) -> ClusterCard {
    card_with_lists(member, now).0
}

pub(in crate::ui) fn card_with_lists(
    member: ClusterRead,
    now: Timestamp,
) -> (ClusterCard, ProblemLists) {
    let telemetry = member
        .telemetry
        .as_ref()
        .filter(|_| member.blocked.is_none());
    let (model, lists) = read(
        telemetry,
        &member.cluster,
        Some(&member.server),
        &member.thresholds,
        now,
    );
    let state = state_of(&member, &model.status);
    let usable = telemetry.filter(|_| state.counts());
    let tiles: Vec<ProblemTile> = model
        .tiles
        .into_iter()
        .map(|tile| match usable {
            Some(_) => tile,
            None => ProblemTile {
                missing: state.missing(),
                count: None,
                level: ThresholdLevel::Unknown,
                ..tile
            },
        })
        .collect();
    let counts = ProblemCounts::from_fn(|category| {
        tiles
            .iter()
            .find(|tile| tile.category == category)
            .and_then(|tile| tile.count)
    });
    let (cpu, memory, metrics_notice) = match (usable, model.metrics) {
        (None, _) => (None, None, None),
        (Some(_), MetricsPanel::Waiting) => (None, None, Some(MetricsNotice::Waiting)),
        (Some(_), MetricsPanel::NotInstalled { .. }) => {
            (None, None, Some(MetricsNotice::NotInstalled))
        }
        (
            Some(_),
            MetricsPanel::Tiles {
                cpu,
                memory,
                notice,
            },
        ) => (Some(cpu), Some(memory), notice.map(MetricsNotice::Warning)),
    };
    let level = [cpu.as_ref(), memory.as_ref()]
        .into_iter()
        .flatten()
        .map(|metric| metric.level)
        .fold(counts.overall_level(&member.thresholds), Ord::max);
    // Values carried from an earlier feed are shown, but check nothing now: the card is not
    // complete, and its problems cover nothing across clusters until its own feed reads (#1261).
    let current = usable.filter(|telemetry| !telemetry.carried);
    let badge = current.and_then(|telemetry| telemetry.snapshot.problem_badge());
    let card = ClusterCard {
        version: usable.and_then(|t| match &t.snapshot.version {
            VersionCheck::Known(version) => Some(version.clone()),
            VersionCheck::Waiting | VersionCheck::Unknown => None,
        }),
        carried: usable.is_some_and(|t| t.carried),
        complete: current.is_some_and(|telemetry| {
            telemetry.snapshot.unchecked.is_empty() && telemetry.snapshot.unverified.is_empty()
        }),
        short_kinds: if usable.is_some() {
            short_kinds(&lists)
        } else {
            Vec::new()
        },
        feed: usable.map(FeedId::of),
        // Covered when a kind that can hold a problem was read, whether or not one was found.
        badge,
        // As the counts are, those of an earlier feed are shown while its own starts.
        held: usable.map_or_else(Arc::default, |t| Arc::clone(&t.snapshot.held)),
        problems: current
            .filter(|_| badge.is_some())
            .map(|telemetry| counted_problems(&telemetry.snapshot)),
        suppressed: current.map_or(0, |telemetry| telemetry.snapshot.suppressed_count),
        server: member.server,
        definition: member.definition,
        fingerprint: member.fingerprint,
        cluster: member.cluster,
        shown: member.shown,
        tag: member.tag,
        state,
        tiles,
        counts,
        thresholds: member.thresholds,
        level,
        cpu,
        memory,
        metrics_notice,
    };
    (card, lists)
}

pub(in crate::ui) fn level_color(level: ThresholdLevel, theme: &Theme) -> Hsla {
    match level {
        ThresholdLevel::Warning => severity_color(Some(ProblemSeverity::Warning), theme),
        ThresholdLevel::Unknown => severity_color(None, theme),
        ThresholdLevel::Healthy => theme.foreground,
    }
}

/// The history window drawn on compact cluster cards.
pub(in crate::ui) const CARD_HISTORY_RANGE: HistoryRange = HistoryRange::OneHour;

/// The sparkline stroke colour for `level`: the theme's primary colour while healthy, otherwise
/// the same colour as the reading ([`level_color`]).
pub(in crate::ui) fn sparkline_color(level: ThresholdLevel, theme: &Theme) -> Hsla {
    if level == ThresholdLevel::Healthy {
        theme.primary
    } else {
        level_color(level, theme)
    }
}

impl MetricTile {
    fn card_value(&self) -> String {
        match self.used_percent {
            Some(percent) => format!("{} · {percent}%", self.shown_value()),
            None => self.shown_value().to_owned(),
        }
    }

    /// Require three actual readings, then drop only the padding before the first.
    pub(super) fn card_history(&self) -> Option<SparklineShape> {
        let shape = self.history(CARD_HISTORY_RANGE);
        shape.values().iter().flatten().nth(2)?;
        Some(shape.tail(super::collected_steps(shape.values())))
    }
}

/// The visible label of a short-workloads row for one kind, such as `Deployments short of replicas`.
pub(in crate::ui) fn short_kind_label(kind_label: &str) -> String {
    format!("{kind_label} short of replicas")
}

/// Accessible name of a card count row or button, carrying the value (or "not checked yet" for
/// [`NO_VALUE`]) and whether activating it opens the list.
pub(in crate::ui) fn count_link_label(
    cluster: Option<&str>,
    label: &str,
    value: &str,
    opens_list: bool,
) -> String {
    let summary = if value.is_empty() {
        label.to_owned()
    } else if value == NO_VALUE {
        format!("{label}: not checked yet")
    } else {
        format!("{label}: {value}")
    };
    let summary = match cluster {
        Some(shown) => format!("{shown}, {summary}"),
        None => summary,
    };
    if opens_list {
        format!("{summary}. Open the list")
    } else {
        summary
    }
}

pub(in crate::ui) fn count_link(
    id: String,
    (cluster, label): (Option<&str>, String),
    (value, color): (String, Hsla),
    tile: Option<&ProblemTile>,
    action: Option<Box<dyn Action>>,
    focus: &FocusHandle,
    theme: &Theme,
) -> impl IntoElement {
    let accessible_name = count_link_label(cluster, &label, &value, action.is_some());
    let value_id = SharedString::from(format!("{id}-value"));
    let content = h_flex()
        .w_full()
        .min_w_0()
        .justify_between()
        .gap_2()
        .text_xs()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(
            div()
                .id(value_id)
                .flex_none()
                .whitespace_nowrap()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .child(value)
                .test_support(),
        );
    match action {
        // A button, so Tab reaches it and Enter or Space opens it.
        Some(action) => Button::new(SharedString::from(id))
            .accessibility_label(accessible_name)
            .ghost()
            .compact()
            .w_full()
            .h_auto()
            .min_h_8()
            .py_1()
            .child(content)
            .on_click(registry::on_click_dyn_in(focus.clone(), action))
            .into_any_element(),
        None => div()
            .id(SharedString::from(id))
            .aria_label(accessible_name)
            .when_some(tile, |el, tile| {
                let text = tile.description();
                el.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
            })
            .w_full()
            .min_w_0()
            .px_1()
            .rounded_sm()
            .child(content)
            .test_support()
            .into_any_element(),
    }
}

fn metric_row(
    card: &ClusterCard,
    resource: &str,
    metric: &MetricTile,
    theme: &Theme,
    part: &mut CardPart<'_>,
) -> AnyElement {
    let id = format!("set-card-{resource}-{}", card.cluster);
    let value = metric.card_value();
    let shape = metric.card_history();
    let span = shape.as_ref().map_or_else(
        || "Collecting".to_owned(),
        |shape| format!("last {}", history_span(shape.values().len())),
    );
    let chart = shape.map(|shape| {
        let label = format!("{}, {}", card.shown, metric.chart_label(&span));
        let line = sparkline_color(metric.level, theme);
        part(
            id.clone(),
            div()
                .h(px(SPARKLINE_HEIGHT))
                .w_full()
                .child(sparkline_keyboard(shape, line, label))
                .into_any_element(),
        )
    });
    v_flex()
        .id(SharedString::from(id))
        .aria_label(format!("{}, {span}", metric.current_description(&value)))
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(
            h_flex()
                .justify_between()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(metric.label)
                .child(
                    div()
                        .id("history-window")
                        .aria_label(span.clone())
                        .child(span)
                        .test_support(),
                ),
        )
        .child(
            div()
                .text_xs()
                .text_color(level_color(metric.level, theme))
                .child(value),
        )
        .children(chart)
        .test_support()
        .into_any_element()
}

/// Wraps each control of a card, by a key of its own, so the screen can scroll to it.
pub(in crate::ui) type CardPart<'a> = dyn FnMut(String, AnyElement) -> AnyElement + 'a;

pub(in crate::ui) enum CardLayout {
    Dashboard,
    Home,
}

pub(super) fn home_note_tooltip(note: String) -> Tooltip {
    cap_width(Tooltip::new(note))
}

/// Put the tooltip on the truncated text. Button tooltips also become accessible
/// descriptions, which would repeat the full name already in the button label.
pub(in crate::ui) fn cluster_name(shown: &str) -> Stateful<Div> {
    let name = SharedString::from(shown.to_owned());
    div()
        .id("cluster-name")
        .min_w_0()
        .truncate()
        .child(name.clone())
        .tooltip(move |window, cx| cap_width(Tooltip::new(name.clone())).build(window, cx))
}

/// The whole header opens the cluster, including while its counts are unavailable.
pub(in crate::ui) fn home_header(
    cluster: &str,
    shown: &str,
    title: impl IntoElement,
    focus: &FocusHandle,
    action: Box<dyn Action>,
) -> AnyElement {
    let button = Button::new(SharedString::from(format!("home-open-{cluster}")))
        .accessibility_label(format!("Open {shown}"))
        .link()
        .w_full()
        .child(
            h_flex()
                .w_full()
                .justify_between()
                .gap_2()
                .child(title)
                .child(div().flex_none().text_xs().child("Open")),
        )
        .on_click(registry::on_click_dyn_in(focus.clone(), action));
    // Fixed height, as a plain name had, so cards line up whatever their header holds.
    v_flex()
        .h_8()
        .justify_center()
        .child(button)
        .into_any_element()
}

/// Draws `card`. A click on its name or a count performs what `actions` names, from `focus`.
pub(in crate::ui) fn render_card(
    card: &ClusterCard,
    actions: &CardActions,
    focus: &FocusHandle,
    theme: &Theme,
    layout: CardLayout,
    part: &mut CardPart<'_>,
) -> Stateful<Div> {
    let cluster = &card.cluster;
    let opens = card.state.counts();
    let home = matches!(layout, CardLayout::Home);
    let title = h_flex()
        .gap_1()
        .min_w_0()
        .font_weight(FontWeight::SEMIBOLD)
        .text_sm()
        .child(cluster_name(&card.shown))
        .when_some(card.tag, |el, tag| el.child(tag_dot(cluster, tag, theme)));
    let open_member = (home || opens)
        .then(|| actions(card, CardTarget::Cluster))
        .flatten();
    let header = match open_member {
        // A button, so Tab reaches it and Enter or Space opens the member.
        Some(action) if home => home_header(cluster, &card.shown, title, focus, action),
        Some(action) => Button::new(SharedString::from(format!("set-card-open-{cluster}")))
            .accessibility_label(format!("Open {}", card.shown))
            .ghost()
            .compact()
            .child(title)
            .on_click(registry::on_click_dyn_in(focus.clone(), action))
            .into_any_element(),
        None => div()
            .id(SharedString::from(format!("set-card-open-{cluster}")))
            .aria_label(card.shown.clone())
            .child(title)
            .test_support()
            .into_any_element(),
    };
    let header = part(format!("set-card-open-{cluster}"), header);
    let rows = card
        .tiles
        .iter()
        .filter(|tile| opens && !tile.hidden())
        .flat_map(|tile| {
            let name = category_name(tile.category);
            let links_kinds =
                tile.category == ProblemCategory::ShortWorkloads && card.short_kinds.len() > 1;
            let opens_count = if home {
                tile.count.is_some_and(|count| count > 0)
            } else {
                tile.opens_list()
            };
            let target = (opens_count
                && (home || !links_kinds)
                && (tile.category != ProblemCategory::ShortWorkloads
                    || !card.short_kinds.is_empty()))
            .then(|| CardTarget::Problem {
                category: name,
                kind: (!links_kinds && tile.category == ProblemCategory::ShortWorkloads)
                    .then(|| card.short_kinds.first().map(|kind| (*kind).to_owned()))
                    .flatten(),
            });
            let mut rows = vec![
                count_link(
                    format!("set-card-{cluster}-{name}"),
                    (Some(&card.shown), tile.label.to_owned()),
                    (tile.value(), card.problem_color(tile, theme)),
                    Some(tile),
                    target.and_then(|target| actions(card, target)),
                    focus,
                    theme,
                )
                .into_any_element(),
            ];
            if links_kinds && opens_count {
                rows.extend(card.short_kinds.iter().filter_map(|kind| {
                    let label = kind_entry(kind).map_or(*kind, |(_, label)| label);
                    let action = actions(
                        card,
                        CardTarget::Problem {
                            category: name,
                            kind: Some((*kind).to_owned()),
                        },
                    )?;
                    Some(
                        count_link(
                            format!("set-card-{cluster}-{name}-{kind}"),
                            (Some(&card.shown), short_kind_label(label)),
                            (String::new(), theme.foreground),
                            None,
                            Some(action),
                            focus,
                            theme,
                        )
                        .into_any_element(),
                    )
                }));
            }
            rows
        });
    let held_rows = held::counts(&card.held).filter(|_| opens).map(
        |HeldCount {
             kind, label, count, ..
         }| {
            let target = CardTarget::Problem {
                category: held::HELD,
                kind: Some(kind.to_owned()),
            };
            count_link(
                format!("set-card-{cluster}-{}-{kind}", held::HELD),
                (Some(&card.shown), label.to_owned()),
                (count.to_string(), theme.foreground),
                None,
                actions(card, target),
                focus,
                theme,
            )
            .into_any_element()
        },
    );
    let held_note = opens
        .then(|| {
            held::unchecked_note(
                format!("set-card-held-unchecked-{cluster}"),
                &card.held,
                theme,
            )
        })
        .flatten();
    let rows: Vec<_> = rows
        .chain(held_rows)
        .collect::<Vec<_>>()
        .into_iter()
        .enumerate()
        .map(|(at, row)| part(format!("set-card-row-{cluster}-{at}"), row))
        .collect();
    let note = card.note().map(|note| {
        div()
            .id(SharedString::from(format!("set-card-note-{cluster}")))
            .aria_label(note.clone())
            .text_xs()
            .text_color(card.note_color(theme))
            .when(home, |el| {
                let full = note.clone();
                el.line_height(rems(1.))
                    .line_clamp(2)
                    .text_ellipsis()
                    .tooltip(move |window, cx| home_note_tooltip(full.clone()).build(window, cx))
            })
            .child(note)
            .test_support()
            .into_any_element()
    });
    // Reserve both lines even when there is no message.
    let note = if home {
        Some(div().h_8().children(note).into_any_element())
    } else {
        note
    };
    v_flex()
        .id(SharedString::from(format!("set-card-{cluster}")))
        .aria_label(card.description())
        .w(px(CARD_WIDTH))
        .flex_none()
        .gap_1()
        .p_3()
        .rounded(theme.radius)
        .border_1()
        .border_color(card.tone().border(theme))
        .child(header)
        .children(note)
        .children(rows)
        .children(held_note)
        .when(card.cpu.is_some() || card.memory.is_some(), |el| {
            let metrics = [("cpu", &card.cpu), ("memory", &card.memory)]
                .into_iter()
                .filter_map(|(resource, tile)| {
                    Some(metric_row(card, resource, tile.as_ref()?, theme, part))
                });
            el.child(h_flex().gap_2().children(metrics))
        })
}
