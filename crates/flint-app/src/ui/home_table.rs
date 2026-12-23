//! Compact table mode, filtering, sorting, and healthy-cluster folding for Home (#1300).
//!
//! Pure functions here decide the layout default, which clusters match the active filter, which
//! healthy clusters fold into the "N healthy clusters" line, and how compact table rows sort, so
//! every rule is unit-tested without opening a window.

use std::cmp::Ordering;

use flint_core::problems::ProblemSeverity;
use flint_core::settings::{ClusterPin, ClusterTag, HomeLayout};
use flint_core::thresholds::ThresholdLevel;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::cluster_tag::tag_dot;
use super::dashboard::NO_VALUE;
use super::dashboard::cluster_card::{self, CardTone, WORRY_CRITICAL, WORRY_NONE, WORRY_WARNING};
use super::dashboard::held;
use super::focus::Reveals;
use super::home::{self, HomeCard, OnSignIn, Standing, WatchedCard};
use super::icons::FlintIcon;
use super::registry::{self, SelectCluster, SortHomeTable, ToggleHomeHealthy};
use super::theme::{severity_color, status_dot};
use super::version_skew::VersionFilter;

/// Watched clusters above this count default to compact table mode when no layout is saved.
pub(super) const COMPACT_THRESHOLD: usize = 8;

/// The layout Home uses for `watched_count` watched clusters (before filtering) and any `saved`
/// user preference.
pub(super) fn resolve_layout(saved: Option<HomeLayout>, watched_count: usize) -> HomeLayout {
    saved.unwrap_or(if watched_count > COMPACT_THRESHOLD {
        HomeLayout::Compact
    } else {
        HomeLayout::Cards
    })
}

/// Filter watched clusters by health / problem severity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SeverityFilter {
    #[default]
    All,
    /// Clusters with any critical or warning problem or threshold warning.
    Problems,
    Critical,
    Warning,
    /// Healthy, fully checked clusters.
    Healthy,
}

impl SeverityFilter {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::All => "All severities",
            Self::Problems => "Problems",
            Self::Critical => "Critical",
            Self::Warning => "Warning",
            Self::Healthy => "Healthy",
        }
    }

    pub(super) fn next(self) -> Self {
        match self {
            Self::All => Self::Problems,
            Self::Problems => Self::Critical,
            Self::Critical => Self::Warning,
            Self::Warning => Self::Healthy,
            Self::Healthy => Self::All,
        }
    }
}

/// Filter watched clusters by their telemetry coverage standing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CoverageFilter {
    #[default]
    All,
    Checked,
    Partial,
    Starting,
    SignIn,
    Unavailable,
    /// Nothing was read: it needs a sign-in, is starting or is unavailable.
    Unchecked,
}

impl CoverageFilter {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::All => "All coverage",
            Self::Checked => "Fully checked",
            Self::Partial => "Partly checked",
            Self::Starting => "Starting",
            Self::SignIn => "Needs sign-in",
            Self::Unavailable => "Unavailable",
            Self::Unchecked => "Not checked",
        }
    }

    pub(super) fn next(self) -> Self {
        match self {
            Self::All => Self::Unchecked,
            Self::Unchecked => Self::Checked,
            Self::Checked => Self::Partial,
            Self::Partial => Self::Starting,
            Self::Starting => Self::SignIn,
            Self::SignIn => Self::Unavailable,
            Self::Unavailable => Self::All,
        }
    }

    /// Whether it keeps a cluster that stands as `standing`. Home's counts count by this too.
    pub(super) fn keeps(self, standing: Standing) -> bool {
        match self {
            Self::All => true,
            Self::Checked => standing == Standing::Checked,
            Self::Partial => standing == Standing::Partial,
            Self::Starting => standing == Standing::Starting,
            Self::SignIn => standing == Standing::SignIn,
            Self::Unavailable => standing == Standing::Unavailable,
            Self::Unchecked => matches!(
                standing,
                Standing::Starting | Standing::SignIn | Standing::Unavailable
            ),
        }
    }

    /// The name [`registry::FilterHomeCoverage`] takes.
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Checked => "checked",
            Self::Partial => "partial",
            Self::Starting => "starting",
            Self::SignIn => "sign-in",
            Self::Unavailable => "unavailable",
            Self::Unchecked => "not-checked",
        }
    }

    pub(super) fn from_id(id: &str) -> Option<Self> {
        std::iter::successors(Some(Self::All), |filter| {
            Some(filter.next()).filter(|next| *next != Self::All)
        })
        .find(|filter| filter.id() == id)
    }
}

/// Active filters on the Home screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HomeFilter {
    /// Substring filter on cluster context or display name (follows the sidebar filter).
    pub query: String,
    /// Saved cluster set name, when filtered to one set.
    pub set: Option<String>,
    pub severity: SeverityFilter,
    pub coverage: CoverageFilter,
    pub version: VersionFilter,
    /// Only clusters with something paused, held or protected.
    pub held: bool,
}

impl HomeFilter {
    /// Only the clusters `coverage` keeps.
    pub(super) fn by_coverage(coverage: CoverageFilter) -> Self {
        Self {
            coverage,
            ..Self::default()
        }
    }

    /// Only the clusters `version` keeps.
    pub(super) fn by_version(version: VersionFilter) -> Self {
        Self {
            version,
            ..Self::default()
        }
    }

    /// Whether any filter dimension is active.
    pub(super) fn is_active(&self) -> bool {
        !self.query.trim().is_empty() || self.has_local_filters()
    }

    /// Whether any Home-local filter (other than the sidebar name query) is active.
    pub(super) fn has_local_filters(&self) -> bool {
        self.set.is_some() || self.reads_clusters()
    }

    /// Whether it filters by what was read from a cluster, which only a watched one has.
    fn reads_clusters(&self) -> bool {
        self.severity != SeverityFilter::All
            || self.coverage != CoverageFilter::All
            || self.version != VersionFilter::All
            || self.held
    }
}

/// Summary health of one watched cluster, for compact rows and severity filtering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowHealth {
    Healthy,
    /// Nothing counts, and suppressions hide problems.
    Suppressed,
    Unknown,
    Warning,
    Critical,
}

impl RowHealth {
    /// Worst highest: Critical (3) > Warning (2) > Unknown, Suppressed (1) > Healthy (0).
    pub(super) fn rank(self) -> u8 {
        match self {
            Self::Healthy => 0,
            Self::Unknown | Self::Suppressed => 1,
            Self::Warning => 2,
            Self::Critical => 3,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Warning => "warning",
            Self::Unknown => "unknown",
            Self::Suppressed => "suppressed",
            Self::Healthy => "healthy",
        }
    }
}

/// Computes the [`RowHealth`] of a watched cluster.
pub(super) fn row_health(watched: &WatchedCard<'_>) -> RowHealth {
    let Some(home) = watched.card else {
        return RowHealth::Unknown;
    };
    let worry = home.card.worry();
    if worry == WORRY_CRITICAL {
        return RowHealth::Critical;
    }
    if worry == WORRY_WARNING || home.card.tone() == CardTone::Warning {
        return RowHealth::Warning;
    }
    if is_healthy_checked(watched) {
        RowHealth::Healthy
    } else if watched.standing() == Standing::Checked && home.card.suppressed > 0 {
        RowHealth::Suppressed
    } else {
        RowHealth::Unknown
    }
}

/// Whether `watched` is healthy and fully checked, so it can fold into the "N healthy clusters"
/// line: fully checked standing, no problems, none suppressed, no threshold warnings, and not
/// stale.
pub(super) fn is_healthy_checked(watched: &WatchedCard<'_>) -> bool {
    if watched.standing() != Standing::Checked {
        return false;
    }
    let Some(home) = watched.card else {
        return false;
    };
    !home.stale()
        && home.card.suppressed == 0
        && home.card.worry() == WORRY_NONE
        && home.card.tone() == CardTone::Plain
}

/// Whether healthy, fully checked clusters should fold into the summary line.
///
/// Expanding manually, filtering for healthy clusters, by coverage, by version or for holds, or
/// searching by name shows matching healthy clusters directly rather than hiding them behind the fold.
pub(super) fn should_fold_healthy(filter: &HomeFilter, healthy_expanded: bool) -> bool {
    !healthy_expanded
        && filter.query.trim().is_empty()
        && filter.severity != SeverityFilter::Healthy
        && filter.coverage == CoverageFilter::All
        && filter.version == VersionFilter::All
        && !filter.held
}

/// Splits `watched` indices into `(attention, healthy)`, preserving their order.
pub(super) fn partition_healthy(watched: &[WatchedCard<'_>]) -> (Vec<usize>, Vec<usize>) {
    let mut attention = Vec::new();
    let mut healthy = Vec::new();
    for (index, item) in watched.iter().enumerate() {
        if is_healthy_checked(item) {
            healthy.push(index);
        } else {
            attention.push(index);
        }
    }
    (attention, healthy)
}

/// Text of the healthy-clusters fold line: "1 healthy cluster" or "N healthy clusters".
/// `holds` follows it: what is held on them ([`held::sum`]).
pub(super) fn healthy_fold_label(count: usize, holds: Option<String>) -> String {
    let clusters = if count == 1 { "cluster" } else { "clusters" };
    match holds {
        Some(holds) => format!("{count} healthy {clusters} · {holds}"),
        None => format!("{count} healthy {clusters}"),
    }
}

/// What the clusters of `healthy` hold together, for [`healthy_fold_label`].
pub(super) fn fold_holds<'a>(
    healthy: impl IntoIterator<Item = &'a WatchedCard<'a>>,
) -> Option<String> {
    held::sum(
        healthy
            .into_iter()
            .filter_map(|item| item.card.map(|home| &*home.card.held)),
    )
}

/// Whether `cluster` / `shown` matches `query` using the sidebar's fuzzy matcher.
pub(super) fn matches_name(cluster: &str, shown: &str, query: &str) -> bool {
    let mut matcher = super::palette_model::Matcher::new(query);
    if matcher.is_empty() {
        return true;
    }
    matcher.points(cluster).is_some() || matcher.points(shown).is_some()
}

/// Whether `cluster` (on `card_server` and/or `summary_server`) is a member of `set_members`,
/// using the same rule as `home_sets`: both context name and API server must match a pin.
pub(super) fn matches_set(
    cluster: &str,
    card_server: Option<&str>,
    summary_server: Option<&str>,
    set_members: Option<&[ClusterPin]>,
) -> bool {
    let Some(members) = set_members else {
        return true;
    };
    members
        .iter()
        .any(|pin| match (card_server, summary_server) {
            (Some(card), Some(summary)) => {
                pin.matches(cluster, card) && pin.matches(cluster, summary)
            }
            (Some(card), None) => pin.matches(cluster, card),
            (None, Some(summary)) => pin.matches(cluster, summary),
            (None, None) => false,
        })
}

/// Whether a watched cluster matches `filter`. `server` is the context's current API server from
/// kubeconfig, and `set_members` are the pinned members of `filter.set` when a set filter is
/// active.
pub(super) fn matches_filter(
    watched: &WatchedCard<'_>,
    server: Option<&str>,
    filter: &HomeFilter,
    set_members: Option<&[ClusterPin]>,
) -> bool {
    if !matches_name(&watched.cluster, &watched.shown, &filter.query) {
        return false;
    }
    if !matches_set(
        &watched.cluster,
        watched.card.map(|home| home.card.server.as_str()),
        server,
        set_members,
    ) {
        return false;
    }
    let health = row_health(watched);
    let severity_ok = match filter.severity {
        SeverityFilter::All => true,
        SeverityFilter::Problems => matches!(health, RowHealth::Critical | RowHealth::Warning),
        SeverityFilter::Critical => health == RowHealth::Critical,
        SeverityFilter::Warning => health == RowHealth::Warning,
        SeverityFilter::Healthy => is_healthy_checked(watched),
    };
    if !severity_ok {
        return false;
    }
    filter.coverage.keeps(watched.standing())
        && filter.version.matches(watched.version())
        && (!filter.held || holds(watched) != Holds::None)
}

/// What is known of the holds on a watched cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Holds {
    /// Every kind is read now, and nothing is held.
    None,
    Some,
    /// Nothing held was found, but not every kind is read now: some could not be, or the values are
    /// an earlier feed's while its own starts.
    Unchecked,
}

pub(super) fn holds(watched: &WatchedCard<'_>) -> Holds {
    let Some(card) = watched.card.map(|home| &home.card) else {
        return Holds::Unchecked;
    };
    if held::counts(&card.held).next().is_some() {
        Holds::Some
    } else if card.state.counts() && !card.carried && held::all_known(&card.held) {
        Holds::None
    } else {
        Holds::Unchecked
    }
}

/// The clusters the Held filter keeps, before the filters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HeldClusters {
    pub held: usize,
    pub unchecked: usize,
    /// Some cluster that was read could not say what it holds.
    pub unreadable: bool,
}

impl HeldClusters {
    pub(super) fn of(watched: &[WatchedCard<'_>]) -> Self {
        let mut all = Self::default();
        for item in watched {
            match holds(item) {
                Holds::Some => all.held += 1,
                Holds::Unchecked => all.unchecked += 1,
                Holds::None => {}
            }
            all.unreadable |= item
                .card
                .is_some_and(|home| held::unchecked(&home.card.held).is_some());
        }
        all
    }

    /// Whether the filter has something to say.
    pub(super) fn offers_filter(self) -> bool {
        self.held > 0 || self.unreadable
    }

    /// "Held (2)", or "Held (2, 1 not checked)".
    pub(super) fn label(self) -> String {
        match self.unchecked {
            0 => format!("Held ({})", self.held),
            unchecked => format!("Held ({}, {unchecked} not checked)", self.held),
        }
    }
}

/// Whether an unwatched row matches `filter`. Unwatched clusters match only when no severity,
/// coverage or version filter is active (since they have no telemetry), and they match name and set.
pub(super) fn matches_unwatched(
    cluster: &str,
    shown: &str,
    server: Option<&str>,
    filter: &HomeFilter,
    set_members: Option<&[ClusterPin]>,
) -> bool {
    if filter.reads_clusters() {
        return false;
    }
    if !matches_name(cluster, shown, &filter.query) {
        return false;
    }
    matches_set(cluster, None, server, set_members)
}

/// Sortable columns of the Home compact table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SortColumn {
    Health,
    Name,
    Coverage,
    Problems,
    Cpu,
    Memory,
    Updated,
}

impl SortColumn {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Name => "name",
            Self::Coverage => "coverage",
            Self::Problems => "problems",
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Updated => "updated",
        }
    }

    pub(super) fn from_id(id: &str) -> Option<Self> {
        [
            Self::Health,
            Self::Name,
            Self::Coverage,
            Self::Problems,
            Self::Cpu,
            Self::Memory,
            Self::Updated,
        ]
        .into_iter()
        .find(|column| column.id() == id)
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Health => "Health",
            Self::Name => "Cluster",
            Self::Coverage => "Coverage",
            Self::Problems => "Problems",
            Self::Cpu => "CPU",
            Self::Memory => "Memory",
            Self::Updated => "Updated",
        }
    }

    /// Natural default direction when clicking this column for the first time.
    pub(super) fn default_descending(self) -> bool {
        !matches!(self, Self::Name)
    }
}

/// Current sort column and direction of the Home compact table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TableSort {
    pub column: SortColumn,
    pub descending: bool,
}

impl Default for TableSort {
    fn default() -> Self {
        Self {
            column: SortColumn::Health,
            descending: true,
        }
    }
}

impl TableSort {
    /// Click on `column`: flip direction if already active, otherwise switch to `column`'s default
    /// direction.
    pub(super) fn toggle(self, column: SortColumn) -> Self {
        if self.column == column {
            Self {
                column,
                descending: !self.descending,
            }
        } else {
            Self {
                column,
                descending: column.default_descending(),
            }
        }
    }
}

/// Extracted data for one compact table row, suitable for pure sorting and rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TableRow {
    pub cluster: String,
    pub shown: String,
    pub tag: Option<ClusterTag>,
    pub health: RowHealth,
    pub standing: Standing,
    pub coverage_text: String,
    pub coverage_tip: Option<String>,
    pub problems: Option<(usize, usize)>,
    pub problems_text: String,
    pub cpu_value: Option<u64>,
    pub cpu_text: String,
    pub cpu_level: ThresholdLevel,
    pub memory_value: Option<u64>,
    pub memory_text: String,
    pub memory_level: ThresholdLevel,
    pub age: Option<u64>,
    pub updated_text: String,
    pub stale: bool,
    /// "Held: 3", or that it was not checked, with the kinds in the tooltip.
    pub held: Option<(String, String)>,
}

fn standing_label(standing: Standing) -> &'static str {
    match standing {
        Standing::Checked => "fully checked",
        Standing::Partial => "partly checked",
        Standing::Starting => "starting",
        Standing::SignIn => "needs sign-in",
        Standing::Unavailable => "unavailable",
    }
}

fn standing_rank(standing: Standing) -> u8 {
    match standing {
        Standing::Checked => 0,
        Standing::Partial => 1,
        Standing::Starting => 2,
        Standing::SignIn => 3,
        Standing::Unavailable => 4,
    }
}

fn compact_age_text(seconds: u64, stale: bool) -> String {
    let base = match seconds {
        0 => "just now".to_owned(),
        1..60 => format!("{seconds} s ago"),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86400 => format!("{} h ago", seconds / 3600),
        _ => format!("{} d ago", seconds / 86400),
    };
    if stale {
        format!("{base} (stale)")
    } else {
        base
    }
}

fn latest_metric_value(tile: &super::dashboard::MetricTile) -> Option<u64> {
    tile.value.as_ref()?;
    tile.shape.values().iter().rev().flatten().next().copied()
}

fn format_problems(
    card: Option<&HomeCard>,
    standing: Standing,
) -> (Option<(usize, usize)>, String) {
    let Some(home) = card else {
        return (None, NO_VALUE.to_owned());
    };
    let Some(badge) = home.card.badge else {
        if standing == Standing::Checked {
            return (Some((0, 0)), "0".to_owned());
        }
        return (None, NO_VALUE.to_owned());
    };
    let critical = badge.critical as usize;
    let warning = badge.warning as usize;
    let total = badge.total() as usize;
    let text = match (critical, warning) {
        (0, 0) => "0".to_owned(),
        (c, 0) => format!("{c} crit"),
        (0, w) => format!("{w} warn"),
        (c, w) => format!("{c} crit, {w} warn"),
    };
    (Some((total, critical)), text)
}

impl TableRow {
    pub(super) fn from_watched(watched: &WatchedCard<'_>) -> Self {
        let standing = watched.standing();
        let health = row_health(watched);
        let coverage_text = watched
            .waiting_for
            .clone()
            .unwrap_or_else(|| standing_label(standing).to_owned());
        let coverage_tip = watched
            .unreachable
            .clone()
            .or_else(|| watched.session_tip.map(str::to_owned))
            .or_else(|| watched.card.and_then(|home| home.card.state.note()));
        let (problems, mut problems_text) = format_problems(watched.card, standing);
        if let Some(hidden) = (watched.card.map(|home| home.card.suppressed)).filter(|n| *n > 0) {
            problems_text.push_str(&format!(" ({hidden} suppressed)"));
        }
        let cpu = watched.card.and_then(|home| home.card.cpu.as_ref());
        let memory = watched.card.and_then(|home| home.card.memory.as_ref());
        let age = watched.card.and_then(|home| home.age);
        let stale = watched.card.is_some_and(HomeCard::stale);
        let updated_text = age
            .map(|secs| compact_age_text(secs, stale))
            .unwrap_or_else(|| NO_VALUE.to_owned());
        Self {
            cluster: watched.cluster.clone(),
            shown: watched.shown.clone(),
            tag: watched.card.and_then(|home| home.card.tag),
            health,
            standing,
            coverage_text,
            coverage_tip,
            problems,
            problems_text,
            cpu_value: cpu.and_then(latest_metric_value),
            cpu_text: cpu.map_or_else(|| NO_VALUE.to_owned(), |m| m.shown_value().to_owned()),
            cpu_level: cpu.map_or(ThresholdLevel::Unknown, |m| m.level),
            memory_value: memory.and_then(latest_metric_value),
            memory_text: memory.map_or_else(|| NO_VALUE.to_owned(), |m| m.shown_value().to_owned()),
            memory_level: memory.map_or(ThresholdLevel::Unknown, |m| m.level),
            age,
            updated_text,
            stale,
            held: watched.card.and_then(|home| held_text(&home.card.held)),
        }
    }
}

fn held_text(held: &flint_core::held::HeldObjects) -> Option<(String, String)> {
    let total: usize = held::counts(held).map(|count| count.count).sum();
    let text = if total > 0 {
        format!("Held: {total}")
    } else {
        "Holds not checked".to_owned()
    };
    Some((text, held::description(held)?))
}

/// Compares two optional values, always placing `None` last regardless of `descending`.
fn cmp_opt<T: Ord>(a: Option<T>, b: Option<T>, descending: bool) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => {
            if descending {
                b.cmp(&a)
            } else {
                a.cmp(&b)
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Deterministic comparison between two compact table rows for `sort`.
pub(super) fn compare_rows(a: &TableRow, b: &TableRow, sort: TableSort) -> Ordering {
    let primary = match sort.column {
        SortColumn::Health => {
            let ord = a.health.rank().cmp(&b.health.rank());
            if sort.descending { ord.reverse() } else { ord }
        }
        SortColumn::Name => {
            let ord = a
                .shown
                .to_lowercase()
                .cmp(&b.shown.to_lowercase())
                .then_with(|| a.cluster.cmp(&b.cluster));
            if sort.descending { ord.reverse() } else { ord }
        }
        SortColumn::Coverage => {
            let ord = standing_rank(a.standing).cmp(&standing_rank(b.standing));
            if sort.descending { ord.reverse() } else { ord }
        }
        SortColumn::Problems => cmp_opt(a.problems, b.problems, sort.descending),
        SortColumn::Cpu => cmp_opt(a.cpu_value, b.cpu_value, sort.descending),
        SortColumn::Memory => cmp_opt(a.memory_value, b.memory_value, sort.descending),
        SortColumn::Updated => cmp_opt(a.age, b.age, sort.descending),
    };
    primary
        .then_with(|| b.health.rank().cmp(&a.health.rank()))
        .then_with(|| cmp_opt(a.problems, b.problems, true))
        .then_with(|| a.shown.to_lowercase().cmp(&b.shown.to_lowercase()))
        .then_with(|| a.cluster.cmp(&b.cluster))
}

/// Sorts `rows` in place according to `sort`.
#[cfg(test)]
pub(super) fn sort_rows(rows: &mut [TableRow], sort: TableSort) {
    rows.sort_by(|a, b| compare_rows(a, b, sort));
}

/// Returns the indices of `rows` sorted according to `sort`.
pub(super) fn sorted_indices(rows: &[TableRow], sort: TableSort) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..rows.len()).collect();
    indices.sort_by(|&i, &j| compare_rows(&rows[i], &rows[j], sort));
    indices
}

/// Orders `rows` for the compact table into `(attention, healthy)` index lists.
///
/// When the healthy fold separator is shown (`!healthy_idx.is_empty() && (fold_healthy ||
/// healthy_expanded)`), attention and healthy rows are sorted within their own groups around the
/// fold line. When no fold separator is shown (e.g., while searching by name or filtering to
/// healthy clusters), all rows are sorted together as one list in the first group.
pub(super) fn table_row_groups(
    rows: &[TableRow],
    attention_idx: &[usize],
    healthy_idx: &[usize],
    fold_healthy: bool,
    healthy_expanded: bool,
    sort: TableSort,
) -> (Vec<usize>, Vec<usize>) {
    let sort_group = |indices: &[usize]| -> Vec<usize> {
        let group_rows: Vec<TableRow> = indices.iter().map(|&i| rows[i].clone()).collect();
        sorted_indices(&group_rows, sort)
            .into_iter()
            .map(|pos| indices[pos])
            .collect()
    };
    let show_fold = !healthy_idx.is_empty() && (fold_healthy || healthy_expanded);
    if show_fold {
        (sort_group(attention_idx), sort_group(healthy_idx))
    } else {
        let all: Vec<usize> = attention_idx.iter().chain(healthy_idx).copied().collect();
        (sort_group(&all), Vec::new())
    }
}

/// Fixed column widths and horizontal chrome of the compact table, sized so all columns (including
/// `Updated`) fit within the minimum supported window width (760 px) while leaving room for the
/// flexible Cluster name column.
const COL_HEALTH_WIDTH: f32 = 62.;
const COL_COVERAGE_WIDTH: f32 = 84.;
const COL_PROBLEMS_WIDTH: f32 = 70.;
const COL_CPU_WIDTH: f32 = 50.;
const COL_MEMORY_WIDTH: f32 = 60.;
const COL_UPDATED_WIDTH: f32 = 72.;
const TABLE_COL_GAP: f32 = 4.;
#[cfg(test)]
const TABLE_COL_COUNT: usize = 7;
const TABLE_ROW_PAD_X: f32 = 8.;
#[cfg(test)]
const TABLE_BORDER_X: f32 = 2.;

/// Total horizontal space taken by the compact table's fixed columns, inter-column gaps, row
/// padding, and outer border (everything except the flexible Cluster name column).
#[cfg(test)]
fn compact_table_fixed_width() -> f32 {
    COL_HEALTH_WIDTH
        + COL_COVERAGE_WIDTH
        + COL_PROBLEMS_WIDTH
        + COL_CPU_WIDTH
        + COL_MEMORY_WIDTH
        + COL_UPDATED_WIDTH
        + TABLE_COL_GAP * (TABLE_COL_COUNT - 1) as f32
        + TABLE_ROW_PAD_X * 2.
        + TABLE_BORDER_X
}

fn health_color(health: RowHealth, theme: &Theme) -> Hsla {
    match health {
        RowHealth::Critical => severity_color(Some(ProblemSeverity::Critical), theme),
        RowHealth::Warning => severity_color(Some(ProblemSeverity::Warning), theme),
        RowHealth::Unknown | RowHealth::Suppressed => theme.muted_foreground,
        RowHealth::Healthy => theme.success,
    }
}

fn problems_color(row: &TableRow, theme: &Theme) -> Hsla {
    match row.problems {
        Some((_, crit)) if crit > 0 => severity_color(Some(ProblemSeverity::Critical), theme),
        Some((total, _)) if total > 0 => severity_color(Some(ProblemSeverity::Warning), theme),
        _ => theme.muted_foreground,
    }
}

/// Renders the expandable "N healthy clusters" toggle line, shared between Cards and Compact mode.
///
/// `holds` says what those clusters hold, which folding them would hide.
pub(super) fn render_healthy_fold(
    count: usize,
    holds: Option<String>,
    expanded: bool,
    theme: &Theme,
) -> impl IntoElement {
    let label = healthy_fold_label(count, holds);
    let chevron = if expanded { "▾" } else { "▸" };
    let action_hint = if expanded {
        format!("{label}, expanded. Activate to fold.")
    } else {
        format!("{label}, folded. Activate to expand.")
    };
    div()
        .id("home-healthy-fold-wrap")
        .child(
            Button::new("home-healthy-fold")
                .xsmall()
                .ghost()
                .accessibility_label(action_hint)
                .tooltip(if expanded {
                    "Fold healthy, fully checked clusters into one summary line."
                } else {
                    "Expand healthy, fully checked clusters."
                })
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(chevron)
                        .child(status_dot(theme.success, true))
                        .child(label),
                )
                .on_click(registry::on_click(ToggleHomeHealthy)),
        )
        .test_support()
}

fn sort_indicator(column: SortColumn, sort: TableSort) -> &'static str {
    if sort.column != column {
        ""
    } else if sort.descending {
        " ↓"
    } else {
        " ↑"
    }
}

fn header_cell(column: SortColumn, sort: TableSort, right_align: bool, theme: &Theme) -> Button {
    let text = format!("{}{}", column.label(), sort_indicator(column, sort));
    let aria = if sort.column == column {
        let dir = if sort.descending {
            "descending"
        } else {
            "ascending"
        };
        format!("Sort by {} ({dir})", column.label())
    } else {
        format!("Sort by {}", column.label())
    };
    let mut btn = Button::new(SharedString::from(format!("home-sort-{}", column.id())))
        .xsmall()
        .ghost()
        .accessibility_label(aria)
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if sort.column == column {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .child(text),
        )
        .on_click(registry::on_click(SortHomeTable {
            column: column.id().to_owned(),
        }));
    if right_align {
        btn = btn.justify_end();
    } else {
        btn = btn.justify_start();
    }
    btn
}

/// Renders one row of the compact table.
#[allow(clippy::too_many_arguments)]
fn render_table_row(
    watched: &WatchedCard<'_>,
    row: &TableRow,
    on_sign_in: &OnSignIn,
    card_handle: &FocusHandle,
    reveals: &mut Reveals<'_>,
    theme: &Theme,
    cx: &App,
) -> Stateful<Div> {
    let cluster = &watched.cluster;
    let shown = &watched.shown;
    let health_dot = status_dot(
        health_color(row.health, theme),
        !matches!(row.health, RowHealth::Unknown | RowHealth::Suppressed),
    );
    let name_btn = Button::new(SharedString::from(format!("home-open-{cluster}")))
        .xsmall()
        .link()
        .accessibility_label(format!("Open {shown}"))
        .child(
            h_flex()
                .gap_1()
                .min_w_0()
                .items_center()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(cluster_card::cluster_name(shown))
                .when_some(row.tag, |el, tag| el.child(tag_dot(cluster, tag, theme))),
        )
        .on_click(registry::on_click(SelectCluster {
            cluster: cluster.clone(),
        }));
    let coverage_tip = row.coverage_tip.clone();
    let row_el = h_flex()
        .id(SharedString::from(format!("home-table-row-{cluster}")))
        .track_focus(card_handle)
        .aria_label(format!(
            "{shown}: {}, {}, problems {}, CPU {}, memory {}, {}{}",
            row.health.label(),
            row.coverage_text,
            row.problems_text,
            row.cpu_text,
            row.memory_text,
            row.updated_text,
            if watched.alerts_off {
                ", alerts off"
            } else {
                ""
            },
        ))
        .w_full()
        .min_w_0()
        .items_center()
        .gap(px(TABLE_COL_GAP))
        .px(px(TABLE_ROW_PAD_X))
        .py_1()
        .border_b_1()
        .border_color(theme.border)
        .hover(|el| el.bg(theme.list_hover))
        // Health
        .child(
            h_flex()
                .w(px(COL_HEALTH_WIDTH))
                .flex_none()
                .gap_1()
                .items_center()
                .overflow_hidden()
                .text_xs()
                .text_color(health_color(row.health, theme))
                .child(health_dot)
                .child(div().min_w_0().truncate().child(row.health.label())),
        )
        // Name (+ inline sign-in/cancel/keep action when needed)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .items_center()
                .overflow_hidden()
                .child(div().min_w_0().child(name_btn))
                .when(watched.alerts_off, |el| {
                    el.child(
                        div()
                            .id(SharedString::from(format!("home-alerts-off-{cluster}")))
                            .aria_label("Alerts off")
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .child(Icon::new(FlintIcon::BellOff).size_3())
                            .tooltip(|window, cx| Tooltip::new("Alerts off").build(window, cx))
                            .test_support(),
                    )
                })
                .when(watched.cancel, |el| {
                    el.child(home::cancel_sign_in_button(cluster, shown))
                })
                .when_some(
                    watched
                        .sign_in
                        .as_ref()
                        .filter(|_| watched.waiting_for.is_none()),
                    |el, sign_in| match sign_in {
                        Ok(target) => el.child(home::sign_in_button(target, shown, on_sign_in)),
                        Err(why) => el.child(home::disabled_sign_in_button(cluster, shown, why)),
                    },
                )
                .when_some(watched.keep.as_ref(), |el, keep| {
                    el.child(home::keep_button_element(cluster, shown, keep))
                })
                .when_some(row.held.clone(), |el, (text, tip)| {
                    el.child(
                        div()
                            .id(SharedString::from(format!("home-table-held-{cluster}")))
                            .aria_label(tip.clone())
                            .flex_none()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(text)
                            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                            .test_support(),
                    )
                }),
        )
        // Coverage
        .child(
            div()
                .id(SharedString::from(format!("home-table-coverage-{cluster}")))
                .w(px(COL_COVERAGE_WIDTH))
                .flex_none()
                .text_xs()
                .text_color(
                    if matches!(row.standing, Standing::SignIn | Standing::Unavailable) {
                        theme.warning
                    } else {
                        theme.muted_foreground
                    },
                )
                .truncate()
                .child(row.coverage_text.clone())
                .when_some(coverage_tip, |el, tip| {
                    el.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                })
                .test_support(),
        )
        // Problems
        .child(
            div()
                .w(px(COL_PROBLEMS_WIDTH))
                .flex_none()
                .text_xs()
                .text_right()
                .font_weight(if row.problems.is_some_and(|(total, _)| total > 0) {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(problems_color(row, theme))
                .truncate()
                .child(row.problems_text.clone()),
        )
        // CPU
        .child(
            div()
                .w(px(COL_CPU_WIDTH))
                .flex_none()
                .text_xs()
                .text_right()
                .text_color(cluster_card::level_color(row.cpu_level, theme))
                .truncate()
                .child(row.cpu_text.clone()),
        )
        // Memory
        .child(
            div()
                .w(px(COL_MEMORY_WIDTH))
                .flex_none()
                .text_xs()
                .text_right()
                .text_color(cluster_card::level_color(row.memory_level, theme))
                .truncate()
                .child(row.memory_text.clone()),
        )
        // Last update
        .child(
            div()
                .w(px(COL_UPDATED_WIDTH))
                .flex_none()
                .text_xs()
                .text_right()
                .text_color(if row.stale {
                    theme.warning
                } else {
                    theme.muted_foreground
                })
                .truncate()
                .child(row.updated_text.clone()),
        )
        .test_support();
    reveals.block(format!("table-row-{cluster}"), row_el, cx)
}

/// Renders the compact table header and rows, with optional folded healthy clusters.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_table(
    attention: &[(&WatchedCard<'_>, TableRow)],
    healthy: &[(&WatchedCard<'_>, TableRow)],
    fold_healthy: bool,
    healthy_expanded: bool,
    sort: TableSort,
    on_sign_in: &OnSignIn,
    card_handles: &mut Vec<FocusHandle>,
    reveals: &mut Reveals<'_>,
    theme: &Theme,
    cx: &App,
) -> impl IntoElement {
    let header = h_flex()
        .id("home-table-header")
        .w_full()
        .min_w_0()
        .items_center()
        .gap(px(TABLE_COL_GAP))
        .px(px(TABLE_ROW_PAD_X))
        .py_1()
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .w(px(COL_HEALTH_WIDTH))
                .flex_none()
                .overflow_hidden()
                .child(header_cell(SortColumn::Health, sort, false, theme)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(header_cell(SortColumn::Name, sort, false, theme)),
        )
        .child(
            div()
                .w(px(COL_COVERAGE_WIDTH))
                .flex_none()
                .overflow_hidden()
                .child(header_cell(SortColumn::Coverage, sort, false, theme)),
        )
        .child(
            div()
                .w(px(COL_PROBLEMS_WIDTH))
                .flex_none()
                .overflow_hidden()
                .child(header_cell(SortColumn::Problems, sort, true, theme)),
        )
        .child(
            div()
                .w(px(COL_CPU_WIDTH))
                .flex_none()
                .overflow_hidden()
                .child(header_cell(SortColumn::Cpu, sort, true, theme)),
        )
        .child(
            div()
                .w(px(COL_MEMORY_WIDTH))
                .flex_none()
                .overflow_hidden()
                .child(header_cell(SortColumn::Memory, sort, true, theme)),
        )
        .child(
            div()
                .w(px(COL_UPDATED_WIDTH))
                .flex_none()
                .overflow_hidden()
                .child(header_cell(SortColumn::Updated, sort, true, theme)),
        )
        .test_support();

    let mut table = v_flex()
        .id("home-table")
        .w_full()
        .min_w_0()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .child(reveals.block("table-header", header, cx));

    for (watched, row) in attention {
        let handle = reveals.handle(format!("card-{}", watched.cluster), cx);
        card_handles.push(handle.clone());
        table = table.child(render_table_row(
            watched, row, on_sign_in, &handle, reveals, theme, cx,
        ));
    }

    if !healthy.is_empty() {
        if fold_healthy || healthy_expanded {
            table = table.child(div().px_2().py_1().child(reveals.block(
                "healthy-fold",
                render_healthy_fold(
                    healthy.len(),
                    fold_holds(healthy.iter().map(|(watched, _)| *watched)),
                    !fold_healthy,
                    theme,
                ),
                cx,
            )));
        }
        if !fold_healthy {
            for (watched, row) in healthy {
                let handle = reveals.handle(format!("card-{}", watched.cluster), cx);
                card_handles.push(handle.clone());
                table = table.child(render_table_row(
                    watched, row, on_sign_in, &handle, reveals, theme, cx,
                ));
            }
        }
    }

    table.test_support()
}

#[cfg(test)]
mod tests {
    use flint_core::cluster_status::FeedSource;
    use flint_core::keep_watching::KeepWatching;
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemReason, ProblemSubject};
    use flint_core::settings::{ClusterPin, HomeLayout};
    use flint_core::thresholds::ThresholdLevel;
    use jiff::Timestamp;

    use super::super::clusters::Coverage;
    use super::super::dashboard::cluster_card::{CardState, ClusterRead};
    use super::super::dashboard::held::tests::held as held_of;
    use super::super::home::{self, HOME_PAD_X, HomeCard, HomeRead, STALE_AFTER_SECS, WatchedCard};
    use super::super::version_skew::VersionFilter;
    use super::super::workspace::{DEFAULT_SIDEBAR_WIDTH, MIN_WINDOW_SIZE};
    use super::{
        COMPACT_THRESHOLD, CoverageFilter, HeldClusters, HomeFilter, SeverityFilter, SortColumn,
        TableRow, TableSort, compact_table_fixed_width, fold_holds, healthy_fold_label,
        is_healthy_checked, matches_filter, matches_name, matches_unwatched, partition_healthy,
        resolve_layout, should_fold_healthy, sort_rows, table_row_groups,
    };

    fn watching() -> Coverage {
        Coverage::Watching {
            source: FeedSource::Kept,
        }
    }

    fn problem(kind: ProblemKind, name: &str) -> Problem {
        Problem {
            id: ProblemId {
                cluster: "c".into(),
                kind,
                subject: ProblemSubject::Pod {
                    namespace: "demo".into(),
                    name: name.into(),
                    uid: None,
                },
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: Some(ProblemReason::CrashLoopBackOff),
            detail: None,
            since: None,
        }
    }

    fn make_card(cluster: &str, state: CardState, problems: Option<Vec<Problem>>) -> HomeCard {
        let mut card = home::build(
            vec![HomeRead {
                read: ClusterRead {
                    cluster: cluster.to_owned(),
                    shown: cluster.to_owned(),
                    tag: None,
                    blocked: None,
                    telemetry: None,
                    server: format!("https://{cluster}.example:6443"),
                    definition: 0,
                    fingerprint: 0,
                    thresholds: Default::default(),
                },
                status: KeepWatching::Watching,
                latest_alert: None,
                last_read: None,
            }],
            Timestamp::now(),
        )
        .remove(0);
        card.card.state = state.clone();
        card.card.complete = state == CardState::Live;
        card.card.problems = problems.map(Into::into);
        card.card.recount_badge();
        card
    }

    fn watched<'a>(
        cluster: &str,
        shown: &str,
        coverage: Coverage,
        card: Option<&'a HomeCard>,
    ) -> WatchedCard<'a> {
        WatchedCard {
            cluster: cluster.to_owned(),
            shown: shown.to_owned(),
            coverage,
            keep: None,
            session: None,
            kept: true,
            moved: None,
            session_tip: None,
            card,
            sign_in: None,
            waiting_for: None,
            cancel: false,
            unreachable: None,
            alerts_off: false,
            missing: None,
        }
    }

    #[test]
    fn resolve_layout_defaults_to_compact_above_threshold_and_respects_saved_choice() {
        assert_eq!(resolve_layout(None, 0), HomeLayout::Cards);
        assert_eq!(resolve_layout(None, COMPACT_THRESHOLD), HomeLayout::Cards);
        assert_eq!(
            resolve_layout(None, COMPACT_THRESHOLD + 1),
            HomeLayout::Compact
        );
        assert_eq!(
            resolve_layout(Some(HomeLayout::Compact), 2),
            HomeLayout::Compact
        );
        assert_eq!(
            resolve_layout(Some(HomeLayout::Cards), 32),
            HomeLayout::Cards
        );
    }

    #[test]
    fn healthy_fold_predicate_only_folds_healthy_fully_checked_fresh_clusters() {
        let healthy_card = make_card("ok", CardState::Live, None);
        assert!(is_healthy_checked(&watched(
            "ok",
            "ok",
            watching(),
            Some(&healthy_card)
        )));

        // Partial coverage never folds.
        let partial_card = make_card("part", CardState::Partial("nodes".into()), None);
        assert!(!is_healthy_checked(&watched(
            "part",
            "part",
            watching(),
            Some(&partial_card)
        )));

        // Incomplete check never folds even when Live.
        let mut incomplete_card = make_card("inc", CardState::Live, None);
        incomplete_card.card.complete = false;
        assert!(!is_healthy_checked(&watched(
            "inc",
            "inc",
            watching(),
            Some(&incomplete_card)
        )));

        // Carried values never fold.
        let mut carried_card = make_card("car", CardState::Live, None);
        carried_card.card.carried = true;
        assert!(!is_healthy_checked(&watched(
            "car",
            "car",
            watching(),
            Some(&carried_card)
        )));

        // Stale values never fold.
        let mut stale_card = make_card("old", CardState::Live, None);
        stale_card.age = Some(STALE_AFTER_SECS);
        assert!(!is_healthy_checked(&watched(
            "old",
            "old",
            watching(),
            Some(&stale_card)
        )));

        // Problem or threshold warning never folds.
        let crit_card = make_card(
            "crit",
            CardState::Live,
            Some(vec![problem(ProblemKind::CrashLoop, "web-0")]),
        );
        assert!(!is_healthy_checked(&watched(
            "crit",
            "crit",
            watching(),
            Some(&crit_card)
        )));

        let mut high_cpu = make_card("hot", CardState::Live, None);
        high_cpu.card.level = ThresholdLevel::Warning;
        assert!(!is_healthy_checked(&watched(
            "hot",
            "hot",
            watching(),
            Some(&high_cpu)
        )));

        // Starting (no card) never folds.
        assert!(!is_healthy_checked(&watched(
            "wait",
            "wait",
            watching(),
            None
        )));

        // Needs sign-in never folds.
        assert!(!is_healthy_checked(&watched(
            "auth",
            "auth",
            Coverage::NeedsSignIn {
                may_need_browser: false,
                confirming: false,
                waiting_for: None,
            },
            Some(&healthy_card),
        )));
    }

    #[test]
    fn should_fold_healthy_expands_on_manual_toggle_name_search_or_healthy_filter() {
        let empty = HomeFilter::default();
        assert!(should_fold_healthy(&empty, false));
        assert!(!should_fold_healthy(&empty, true));

        let by_set = HomeFilter {
            set: Some("prod".into()),
            ..Default::default()
        };
        assert!(should_fold_healthy(&by_set, false));

        let by_name = HomeFilter {
            query: "prod".into(),
            ..Default::default()
        };
        assert!(!should_fold_healthy(&by_name, false));

        let by_healthy = HomeFilter {
            severity: SeverityFilter::Healthy,
            ..Default::default()
        };
        assert!(!should_fold_healthy(&by_healthy, false));

        // A count's filter shows every cluster it counted.
        let by_coverage = HomeFilter::by_coverage(CoverageFilter::Checked);
        assert!(!should_fold_healthy(&by_coverage, false));
        let by_version = HomeFilter::by_version(VersionFilter::Minor((1, 37)));
        assert!(!should_fold_healthy(&by_version, false));
    }

    #[test]
    fn healthy_fold_label_pluralizes() {
        assert_eq!(healthy_fold_label(1, None), "1 healthy cluster");
        assert_eq!(healthy_fold_label(5, None), "5 healthy clusters");
        // A hold on a folded cluster is named on the line that hides its card.
        let mut holding = make_card("ctx-a", CardState::Live, None);
        holding.card.held = std::sync::Arc::new(held_of([Some(0), Some(2), Some(0)]));
        let item = watched("ctx-a", "Alpha", watching(), Some(&holding));
        assert!(is_healthy_checked(&item));
        assert_eq!(
            healthy_fold_label(1, fold_holds([&item])),
            "1 healthy cluster · held HPAs: 2"
        );
        let row = TableRow::from_watched(&item);
        assert_eq!(row.held, Some(("Held: 2".into(), "Held HPAs: 2".into())));
    }

    #[test]
    fn filter_matches_name_set_severity_and_coverage() {
        let ok_card = make_card("ctx-a", CardState::Live, None);
        let crit_card = make_card(
            "ctx-b",
            CardState::Live,
            Some(vec![problem(ProblemKind::CrashLoop, "web-0")]),
        );
        let warn_card = make_card(
            "ctx-c",
            CardState::Live,
            Some(vec![problem(ProblemKind::PodPending, "job-1")]),
        );
        let partial_card = make_card("ctx-d", CardState::Partial("events".into()), None);

        let a = watched("ctx-a", "Prod East", watching(), Some(&ok_card));
        let b = watched("ctx-b", "Prod West", watching(), Some(&crit_card));
        let c = watched("ctx-c", "Staging", watching(), Some(&warn_card));
        let d = watched("ctx-d", "Dev", watching(), Some(&partial_card));
        let e = watched(
            "ctx-e",
            "Auth",
            Coverage::NeedsSignIn {
                may_need_browser: false,
                confirming: false,
                waiting_for: None,
            },
            None,
        );

        // Name matches context or display name, case-insensitively.
        let by_name = HomeFilter {
            query: "prod".into(),
            ..Default::default()
        };
        assert!(matches_filter(&a, None, &by_name, None));
        assert!(matches_filter(&b, None, &by_name, None));
        assert!(!matches_filter(&c, None, &by_name, None));

        // Set filter restricts to members whose context and server match the pin.
        let set_members = vec![
            ClusterPin::new("ctx-a".to_owned(), "https://ctx-a.example:6443".to_owned()),
            ClusterPin::new("ctx-c".to_owned(), "https://ctx-c.example:6443".to_owned()),
        ];
        let by_set = HomeFilter {
            set: Some("subset".into()),
            ..Default::default()
        };
        assert!(matches_filter(&a, None, &by_set, Some(&set_members)));
        assert!(!matches_filter(&b, None, &by_set, Some(&set_members)));
        assert!(matches_filter(&c, None, &by_set, Some(&set_members)));

        // Severity filter.
        let problems_only = HomeFilter {
            severity: SeverityFilter::Problems,
            ..Default::default()
        };
        assert!(!matches_filter(&a, None, &problems_only, None));
        assert!(matches_filter(&b, None, &problems_only, None));
        assert!(matches_filter(&c, None, &problems_only, None));

        let crit_only = HomeFilter {
            severity: SeverityFilter::Critical,
            ..Default::default()
        };
        assert!(matches_filter(&b, None, &crit_only, None));
        assert!(!matches_filter(&c, None, &crit_only, None));

        let healthy_only = HomeFilter {
            severity: SeverityFilter::Healthy,
            ..Default::default()
        };
        assert!(matches_filter(&a, None, &healthy_only, None));
        assert!(!matches_filter(&b, None, &healthy_only, None));
        assert!(!matches_filter(&d, None, &healthy_only, None));

        // Holds: a healthy cluster with one is kept, and never folded away. One not checked for
        // them is kept as well: it is not known to hold nothing.
        let holding = |held| {
            let mut card = make_card("ctx-a", CardState::Live, None);
            card.card.held = std::sync::Arc::new(held_of(held));
            card
        };
        let cards = [
            holding([Some(1), Some(0), Some(0)]),
            holding([Some(0), None, Some(0)]),
            holding([Some(0), Some(0), Some(0)]),
        ];
        let items: Vec<_> = cards
            .iter()
            .map(|card| watched("ctx-a", "Alpha", watching(), Some(card)))
            .chain([watched("ctx-x", "Unread", watching(), None)])
            .collect();
        let by_held = HomeFilter {
            held: true,
            ..Default::default()
        };
        let kept: Vec<bool> = items
            .iter()
            .map(|item| matches_filter(item, None, &by_held, None))
            .collect();
        assert_eq!(kept, [true, true, false, true]);
        // Values carried from an earlier feed, while the cluster reconnects, check nothing now.
        let mut reconnecting = holding([Some(0), Some(0), Some(0)]);
        reconnecting.card.carried = true;
        let item = watched("ctx-a", "Alpha", watching(), Some(&reconnecting));
        assert!(matches_filter(&item, None, &by_held, None));
        assert_eq!(HeldClusters::of(&[item]).unchecked, 1);
        assert!(!should_fold_healthy(&by_held, false));
        assert!(by_held.has_local_filters());
        let all = HeldClusters::of(&items);
        assert_eq!(all.label(), "Held (1, 2 not checked)");
        assert!(all.offers_filter());
        assert!(
            HeldClusters::of(&items[1..2]).offers_filter(),
            "HPAs unread"
        );
        assert!(!HeldClusters::of(&items[2..]).offers_filter());
        assert_eq!(
            TableRow::from_watched(&items[1]).held,
            Some((
                "Holds not checked".into(),
                "Holds could not be checked: HPAs.".into()
            ))
        );

        // Coverage filter.
        let unchecked = HomeFilter {
            coverage: CoverageFilter::Unchecked,
            ..Default::default()
        };
        assert!(!matches_filter(&a, None, &unchecked, None));
        // Read in part is not "not checked", as in the summary's count.
        assert!(!matches_filter(&d, None, &unchecked, None));
        assert!(matches_filter(&e, None, &unchecked, None));

        let sign_in_only = HomeFilter {
            coverage: CoverageFilter::SignIn,
            ..Default::default()
        };
        assert!(!matches_filter(&d, None, &sign_in_only, None));
        assert!(matches_filter(&e, None, &sign_in_only, None));
    }

    #[test]
    fn a_coverage_filter_is_found_by_its_id() {
        let mut filter = CoverageFilter::All;
        loop {
            assert_eq!(CoverageFilter::from_id(filter.id()), Some(filter));
            filter = filter.next();
            if filter == CoverageFilter::All {
                break;
            }
        }
        assert_eq!(CoverageFilter::from_id("other"), None);
    }

    #[test]
    fn version_filter_keeps_its_clusters_and_no_unwatched_one() {
        let mut card = make_card("ctx-a", CardState::Live, None);
        card.card.version = Some("v1.37.1".into());
        let read = watched("ctx-a", "ctx-a", watching(), Some(&card));
        let unread = watched("ctx-b", "ctx-b", watching(), None);
        let keeps =
            |version, item| matches_filter(item, None, &HomeFilter::by_version(version), None);
        assert!(keeps(VersionFilter::Minor((1, 37)), &read));
        assert!(!keeps(VersionFilter::Minor((1, 35)), &read));
        assert!(!keeps(VersionFilter::Unread, &read));
        assert!(keeps(VersionFilter::Unread, &unread));
        let filter = HomeFilter::by_version(VersionFilter::Unread);
        assert!(filter.is_active() && filter.has_local_filters());
        assert!(!matches_unwatched("ctx-c", "ctx-c", None, &filter, None));
    }

    #[test]
    fn set_filter_requires_matching_server() {
        let pin = ClusterPin::new("ctx-a".to_owned(), "https://ctx-a.example:6443".to_owned());
        let set_members = vec![pin];
        let by_set = HomeFilter {
            set: Some("prod".into()),
            ..Default::default()
        };

        let matching_card = make_card("ctx-a", CardState::Live, None);
        let mut wrong_server_card = make_card("ctx-a", CardState::Live, None);
        wrong_server_card.card.server = "https://other.example:6443".to_owned();

        let watched_matching = watched("ctx-a", "ctx-a", watching(), Some(&matching_card));
        let watched_wrong_card = watched("ctx-a", "ctx-a", watching(), Some(&wrong_server_card));
        let watched_no_card = watched("ctx-a", "ctx-a", watching(), None);

        // Matching context and server is in the set.
        assert!(matches_filter(
            &watched_matching,
            Some("https://ctx-a.example:6443"),
            &by_set,
            Some(&set_members),
        ));
        // Card read from another server is excluded even when context name matches.
        assert!(!matches_filter(
            &watched_wrong_card,
            Some("https://other.example:6443"),
            &by_set,
            Some(&set_members),
        ));
        // Repointed kubeconfig server excludes a stale card from the old server too.
        assert!(!matches_filter(
            &watched_matching,
            Some("https://other.example:6443"),
            &by_set,
            Some(&set_members),
        ));
        // Without a card yet, the kubeconfig server decides membership.
        assert!(matches_filter(
            &watched_no_card,
            Some("https://ctx-a.example:6443"),
            &by_set,
            Some(&set_members),
        ));
        assert!(!matches_filter(
            &watched_no_card,
            Some("https://other.example:6443"),
            &by_set,
            Some(&set_members),
        ));
        assert!(!matches_filter(
            &watched_no_card,
            None,
            &by_set,
            Some(&set_members),
        ));

        // Unwatched rows apply the same server check.
        assert!(matches_unwatched(
            "ctx-a",
            "ctx-a",
            Some("https://ctx-a.example:6443"),
            &by_set,
            Some(&set_members),
        ));
        assert!(!matches_unwatched(
            "ctx-a",
            "ctx-a",
            Some("https://other.example:6443"),
            &by_set,
            Some(&set_members),
        ));
        assert!(!matches_unwatched(
            "ctx-a",
            "ctx-a",
            None,
            &by_set,
            Some(&set_members),
        ));
    }

    #[test]
    fn name_filter_uses_sidebar_fuzzy_matcher() {
        assert!(matches_name("prod", "prod", "prd"));
        assert!(matches_name("kind-prod-east", "Prod East", "prd"));
        assert!(matches_name("kind-alpha", "kind-alpha", "ka"));
        assert!(!matches_name("staging", "Staging", "prd"));
        assert!(matches_name("staging", "Staging", "   "));
    }

    #[test]
    fn a_cluster_with_suppressed_problems_is_not_folded_as_healthy() {
        let healthy = make_card("a", CardState::Live, Some(Vec::new()));
        let mut hidden = make_card("b", CardState::Live, Some(Vec::new()));
        hidden.card.suppressed = 2;
        assert_eq!(hidden.card.note().as_deref(), Some("2 suppressed."));
        let items = vec![
            watched("a", "a", watching(), Some(&healthy)),
            watched("b", "b", watching(), Some(&hidden)),
        ];
        assert_eq!(partition_healthy(&items), (vec![1], vec![0]));
        // Neither the compact table nor the Healthy filter calls it healthy.
        let row = TableRow::from_watched(&items[1]);
        assert_eq!(row.health.label(), "suppressed");
        assert_eq!(row.problems_text, "0 (2 suppressed)");
        let filter = HomeFilter {
            severity: SeverityFilter::Healthy,
            ..Default::default()
        };
        let kept = |item| matches_filter(item, None, &filter, None);
        assert_eq!([kept(&items[0]), kept(&items[1])], [true, false]);
        // A cluster that went down keeps no count of what it hid.
        hidden.card.take_down(CardState::Waiting);
        assert_eq!(hidden.card.suppressed, 0);
    }

    #[test]
    fn table_row_groups_sorts_all_rows_together_when_fold_hidden() {
        let crit_card = make_card(
            "prod-z",
            CardState::Live,
            Some(vec![problem(ProblemKind::CrashLoop, "web-0")]),
        );
        let healthy_card = make_card("prod-a", CardState::Live, None);
        let watched_items = vec![
            watched("prod-z", "prod-z", watching(), Some(&crit_card)),
            watched("prod-a", "prod-a", watching(), Some(&healthy_card)),
        ];
        let rows: Vec<TableRow> = watched_items.iter().map(TableRow::from_watched).collect();
        let (attention_idx, healthy_idx) = partition_healthy(&watched_items);
        let sort = TableSort {
            column: SortColumn::Name,
            descending: false,
        };

        // During search ("prod"), fold_healthy is false and healthy_expanded is false: no fold
        // separator is shown, so all rows must be sorted together as one list.
        let search_filter = HomeFilter {
            query: "prod".into(),
            ..Default::default()
        };
        let fold_during_search = should_fold_healthy(&search_filter, false);
        assert!(!fold_during_search);
        let (attention_order, healthy_order) = table_row_groups(
            &rows,
            &attention_idx,
            &healthy_idx,
            fold_during_search,
            false,
            sort,
        );
        let shown_order: Vec<&str> = attention_order
            .iter()
            .map(|&i| rows[i].cluster.as_str())
            .collect();
        assert_eq!(shown_order, ["prod-a", "prod-z"]);
        assert!(healthy_order.is_empty());

        // When the fold separator IS shown (folded or expanded), groups remain separated around it.
        let (folded_attn, folded_healthy) =
            table_row_groups(&rows, &attention_idx, &healthy_idx, true, false, sort);
        assert_eq!(
            folded_attn
                .iter()
                .map(|&i| rows[i].cluster.as_str())
                .collect::<Vec<_>>(),
            ["prod-z"]
        );
        assert_eq!(
            folded_healthy
                .iter()
                .map(|&i| rows[i].cluster.as_str())
                .collect::<Vec<_>>(),
            ["prod-a"]
        );
    }

    #[test]
    fn compact_table_fits_within_min_window_width() {
        let available = MIN_WINDOW_SIZE.0 - DEFAULT_SIDEBAR_WIDTH - 2. * HOME_PAD_X;
        let fixed = compact_table_fixed_width();
        assert!(
            fixed + 60. <= available,
            "compact table fixed width ({fixed}px) must fit within {available}px at {}px window \
             width with room for the flexible Cluster column",
            MIN_WINDOW_SIZE.0,
        );
    }

    #[test]
    fn table_sort_toggles_and_sorts_every_column_with_missing_values_last() {
        let default = TableSort::default();
        assert_eq!(default.column, SortColumn::Health);
        assert!(default.descending);
        assert!(!default.toggle(SortColumn::Health).descending);
        let by_name = default.toggle(SortColumn::Name);
        assert_eq!(by_name.column, SortColumn::Name);
        assert!(!by_name.descending);
        assert!(by_name.toggle(SortColumn::Name).descending);

        let mut c_crit = make_card(
            "z-crit",
            CardState::Live,
            Some(vec![
                problem(ProblemKind::CrashLoop, "a"),
                problem(ProblemKind::CrashLoop, "b"),
            ]),
        );
        c_crit.age = Some(30);

        let mut c_warn = make_card(
            "a-warn",
            CardState::Live,
            Some(vec![problem(ProblemKind::PodPending, "p")]),
        );
        c_warn.age = Some(180);

        let mut c_ok = make_card("m-ok", CardState::Live, None);
        c_ok.age = Some(0);

        let w_crit = watched("z-crit", "Zeta", watching(), Some(&c_crit));
        let w_warn = watched("a-warn", "Alpha", watching(), Some(&c_warn));
        let w_ok = watched("m-ok", "Mid", watching(), Some(&c_ok));
        let w_none = watched("b-none", "Beta", watching(), None);

        let mut r_crit = TableRow::from_watched(&w_crit);
        r_crit.cpu_value = Some(2000);
        r_crit.memory_value = Some(512);
        let mut r_warn = TableRow::from_watched(&w_warn);
        r_warn.cpu_value = Some(500);
        r_warn.memory_value = Some(4096);

        let base = vec![
            TableRow::from_watched(&w_ok),
            TableRow::from_watched(&w_none),
            r_warn,
            r_crit,
        ];

        let order = |column: SortColumn, descending: bool| -> Vec<String> {
            let mut rows = base.clone();
            sort_rows(&mut rows, TableSort { column, descending });
            rows.into_iter().map(|r| r.cluster).collect()
        };

        // Health descending: Critical -> Warning -> Unknown -> Healthy.
        assert_eq!(
            order(SortColumn::Health, true),
            ["z-crit", "a-warn", "b-none", "m-ok"]
        );
        // Name ascending: Alpha, Beta, Mid, Zeta.
        assert_eq!(
            order(SortColumn::Name, false),
            ["a-warn", "b-none", "m-ok", "z-crit"]
        );
        // Problems descending: 2, 1, 0, None (missing last).
        assert_eq!(
            order(SortColumn::Problems, true),
            ["z-crit", "a-warn", "m-ok", "b-none"]
        );
        // Problems ascending: 0, 1, 2, None (missing still last!).
        assert_eq!(
            order(SortColumn::Problems, false),
            ["m-ok", "a-warn", "z-crit", "b-none"]
        );
        // CPU descending: 2000, 500, then missing values last.
        let cpu_desc = order(SortColumn::Cpu, true);
        assert_eq!(&cpu_desc[..2], ["z-crit", "a-warn"]);
        // CPU ascending: 500, 2000, then missing values last.
        let cpu_asc = order(SortColumn::Cpu, false);
        assert_eq!(&cpu_asc[..2], ["a-warn", "z-crit"]);
        // Memory descending: 4096, 512, then missing values last.
        let mem_desc = order(SortColumn::Memory, true);
        assert_eq!(&mem_desc[..2], ["a-warn", "z-crit"]);
        // Updated descending (stalest first): 180, 30, 0, None.
        assert_eq!(
            order(SortColumn::Updated, true),
            ["a-warn", "z-crit", "m-ok", "b-none"]
        );
        // Updated ascending (freshest first): 0, 30, 180, None.
        assert_eq!(
            order(SortColumn::Updated, false),
            ["m-ok", "z-crit", "a-warn", "b-none"]
        );
    }

    #[test]
    fn a_sort_column_round_trips_through_its_id() {
        for column in [
            SortColumn::Health,
            SortColumn::Name,
            SortColumn::Coverage,
            SortColumn::Problems,
            SortColumn::Cpu,
            SortColumn::Memory,
            SortColumn::Updated,
        ] {
            assert_eq!(SortColumn::from_id(column.id()), Some(column));
        }
        assert_eq!(SortColumn::from_id("nope"), None);
    }
}
