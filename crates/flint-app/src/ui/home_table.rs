//! Compact table mode, filtering, sorting, and healthy-cluster folding for Home (#1300).
//!
//! Pure functions here decide the layout default, which clusters match the active filter, which
//! healthy clusters fold into the "N healthy clusters" line, and how compact table rows sort, so
//! every rule is unit-tested without opening a window.

use std::cmp::Ordering;

use flint_core::problems::ProblemSeverity;
use flint_core::settings::{ClusterTag, HomeLayout};
use flint_core::thresholds::ThresholdLevel;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::cluster_tag::tag_dot;
use super::dashboard::NO_VALUE;
use super::dashboard::cluster_card::{self, CardTone, WORRY_CRITICAL, WORRY_NONE, WORRY_WARNING};
use super::focus::Reveals;
use super::home::{self, HomeCard, OnSignIn, Standing, WatchedCard};
use super::registry::{self, SelectCluster, SortHomeTable, ToggleHomeHealthy};
use super::theme::{severity_color, status_dot};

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
    /// Anything not fully checked.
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
}

impl HomeFilter {
    /// Whether any filter dimension is active.
    pub(super) fn is_active(&self) -> bool {
        !self.query.trim().is_empty()
            || self.set.is_some()
            || self.severity != SeverityFilter::All
            || self.coverage != CoverageFilter::All
    }

    /// Whether any Home-local filter (other than the sidebar name query) is active.
    pub(super) fn has_local_filters(&self) -> bool {
        self.set.is_some()
            || self.severity != SeverityFilter::All
            || self.coverage != CoverageFilter::All
    }
}

/// Summary health of one watched cluster, for compact rows and severity filtering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowHealth {
    Healthy,
    Unknown,
    Warning,
    Critical,
}

impl RowHealth {
    /// Worst highest: Critical (3) > Warning (2) > Unknown (1) > Healthy (0).
    pub(super) fn rank(self) -> u8 {
        match self {
            Self::Healthy => 0,
            Self::Unknown => 1,
            Self::Warning => 2,
            Self::Critical => 3,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Warning => "warning",
            Self::Unknown => "unknown",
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
    } else {
        RowHealth::Unknown
    }
}

/// Whether `watched` is healthy and fully checked, so it can fold into the "N healthy clusters"
/// line: fully checked standing, no problems, no threshold warnings, and not stale.
pub(super) fn is_healthy_checked(watched: &WatchedCard<'_>) -> bool {
    if watched.standing() != Standing::Checked {
        return false;
    }
    let Some(home) = watched.card else {
        return false;
    };
    !home.stale() && home.card.worry() == WORRY_NONE && home.card.tone() == CardTone::Plain
}

/// Whether healthy, fully checked clusters should fold into the summary line.
///
/// Expanding manually, filtering explicitly for healthy clusters, or searching by name shows
/// matching healthy clusters directly rather than hiding them behind the fold.
pub(super) fn should_fold_healthy(filter: &HomeFilter, healthy_expanded: bool) -> bool {
    !healthy_expanded
        && filter.query.trim().is_empty()
        && filter.severity != SeverityFilter::Healthy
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
pub(super) fn healthy_fold_label(count: usize) -> String {
    if count == 1 {
        "1 healthy cluster".to_owned()
    } else {
        format!("{count} healthy clusters")
    }
}

/// Whether `cluster` / `shown` matches `query` (case-insensitive substring).
pub(super) fn matches_name(cluster: &str, shown: &str, query: &str) -> bool {
    let needle = query.trim();
    if needle.is_empty() {
        return true;
    }
    let needle = needle.to_lowercase();
    cluster.to_lowercase().contains(&needle) || shown.to_lowercase().contains(&needle)
}

/// Whether a watched cluster matches `filter`. `set_members` is the list of context names in
/// `filter.set`, when a set filter is active.
pub(super) fn matches_filter(
    watched: &WatchedCard<'_>,
    filter: &HomeFilter,
    set_members: Option<&[String]>,
) -> bool {
    if !matches_name(&watched.cluster, &watched.shown, &filter.query) {
        return false;
    }
    if let Some(members) = set_members
        && !members.iter().any(|m| m == &watched.cluster)
    {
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
    let standing = watched.standing();
    match filter.coverage {
        CoverageFilter::All => true,
        CoverageFilter::Checked => standing == Standing::Checked,
        CoverageFilter::Partial => standing == Standing::Partial,
        CoverageFilter::Starting => standing == Standing::Starting,
        CoverageFilter::SignIn => standing == Standing::SignIn,
        CoverageFilter::Unavailable => standing == Standing::Unavailable,
        CoverageFilter::Unchecked => standing != Standing::Checked,
    }
}

/// Whether an unwatched row matches `filter`. Unwatched clusters match only when no severity or
/// coverage filter is active (since they have no telemetry), and they match name and set.
pub(super) fn matches_unwatched(
    cluster: &str,
    shown: &str,
    filter: &HomeFilter,
    set_members: Option<&[String]>,
) -> bool {
    if filter.severity != SeverityFilter::All || filter.coverage != CoverageFilter::All {
        return false;
    }
    if !matches_name(cluster, shown, &filter.query) {
        return false;
    }
    if let Some(members) = set_members
        && !members.iter().any(|m| m == cluster)
    {
        return false;
    }
    true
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
        let (problems, problems_text) = format_problems(watched.card, standing);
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
        }
    }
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

fn health_color(health: RowHealth, theme: &Theme) -> Hsla {
    match health {
        RowHealth::Critical => severity_color(Some(ProblemSeverity::Critical), theme),
        RowHealth::Warning => severity_color(Some(ProblemSeverity::Warning), theme),
        RowHealth::Unknown => theme.muted_foreground,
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
pub(super) fn render_healthy_fold(
    count: usize,
    expanded: bool,
    anchor: Option<ScrollAnchor>,
    theme: &Theme,
) -> impl IntoElement {
    let label = healthy_fold_label(count);
    let chevron = if expanded { "▾" } else { "▸" };
    let action_hint = if expanded {
        format!("{label}, expanded. Activate to fold.")
    } else {
        format!("{label}, folded. Activate to expand.")
    };
    div()
        .id("home-healthy-fold-wrap")
        .when_some(anchor, |el, anchor| el.anchor_scroll(Some(anchor)))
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
    anchor: ScrollAnchor,
    reveals: &mut Reveals<'_>,
    theme: &Theme,
    cx: &App,
) -> Stateful<Div> {
    let cluster = &watched.cluster;
    let shown = &watched.shown;
    let health_dot = status_dot(
        health_color(row.health, theme),
        row.health != RowHealth::Unknown,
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
                .child(div().min_w_0().truncate().child(shown.clone()))
                .when_some(row.tag, |el, tag| el.child(tag_dot(cluster, tag, theme))),
        )
        .on_click(registry::on_click(SelectCluster {
            cluster: cluster.clone(),
        }));
    let coverage_tip = row.coverage_tip.clone();
    let row_el = h_flex()
        .id(SharedString::from(format!("home-table-row-{cluster}")))
        .track_focus(card_handle)
        .anchor_scroll(Some(anchor))
        .aria_label(format!(
            "{shown}: {}, {}, problems {}, CPU {}, memory {}, {}",
            row.health.label(),
            row.coverage_text,
            row.problems_text,
            row.cpu_text,
            row.memory_text,
            row.updated_text,
        ))
        .w_full()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(theme.border)
        .hover(|el| el.bg(theme.list_hover))
        // Health
        .child(
            h_flex()
                .w(px(72.))
                .flex_none()
                .gap_1()
                .items_center()
                .text_xs()
                .text_color(health_color(row.health, theme))
                .child(health_dot)
                .child(row.health.label()),
        )
        // Name (+ inline sign-in/cancel/keep action when needed)
        .child(
            h_flex()
                .flex_1()
                .min_w(px(140.))
                .gap_1()
                .items_center()
                .overflow_hidden()
                .child(div().min_w_0().child(name_btn))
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
                }),
        )
        // Coverage
        .child(
            div()
                .id(SharedString::from(format!("home-table-coverage-{cluster}")))
                .w(px(120.))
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
                .w(px(96.))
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
                .w(px(80.))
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
                .w(px(84.))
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
                .w(px(108.))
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
    attention: &[(&WatchedCard<'_>, TableRow, ScrollAnchor)],
    healthy: &[(&WatchedCard<'_>, TableRow, ScrollAnchor)],
    fold_healthy: bool,
    healthy_expanded: bool,
    fold_anchor: Option<ScrollAnchor>,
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
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(theme.border)
        .child(div().w(px(72.)).flex_none().child(header_cell(
            SortColumn::Health,
            sort,
            false,
            theme,
        )))
        .child(div().flex_1().min_w(px(140.)).child(header_cell(
            SortColumn::Name,
            sort,
            false,
            theme,
        )))
        .child(div().w(px(120.)).flex_none().child(header_cell(
            SortColumn::Coverage,
            sort,
            false,
            theme,
        )))
        .child(div().w(px(96.)).flex_none().child(header_cell(
            SortColumn::Problems,
            sort,
            true,
            theme,
        )))
        .child(
            div()
                .w(px(80.))
                .flex_none()
                .child(header_cell(SortColumn::Cpu, sort, true, theme)),
        )
        .child(div().w(px(84.)).flex_none().child(header_cell(
            SortColumn::Memory,
            sort,
            true,
            theme,
        )))
        .child(div().w(px(108.)).flex_none().child(header_cell(
            SortColumn::Updated,
            sort,
            true,
            theme,
        )))
        .test_support();

    let mut table = v_flex()
        .id("home-table")
        .w_full()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .child(reveals.block("table-header", header, cx));

    for (watched, row, anchor) in attention {
        let handle = reveals.handle(format!("card-{}", watched.cluster), cx);
        card_handles.push(handle.clone());
        table = table.child(render_table_row(
            watched,
            row,
            on_sign_in,
            &handle,
            anchor.clone(),
            reveals,
            theme,
            cx,
        ));
    }

    if !healthy.is_empty() {
        if fold_healthy || healthy_expanded {
            table = table.child(div().px_2().py_1().child(reveals.block(
                "healthy-fold",
                render_healthy_fold(healthy.len(), !fold_healthy, fold_anchor, theme),
                cx,
            )));
        }
        if !fold_healthy {
            for (watched, row, anchor) in healthy {
                let handle = reveals.handle(format!("card-{}", watched.cluster), cx);
                card_handles.push(handle.clone());
                table = table.child(render_table_row(
                    watched,
                    row,
                    on_sign_in,
                    &handle,
                    anchor.clone(),
                    reveals,
                    theme,
                    cx,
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
    use flint_core::settings::HomeLayout;
    use flint_core::thresholds::ThresholdLevel;
    use jiff::Timestamp;

    use super::super::clusters::Coverage;
    use super::super::dashboard::cluster_card::{CardState, ClusterRead};
    use super::super::home::{self, HomeCard, HomeRead, STALE_AFTER_SECS, WatchedCard};
    use super::{
        COMPACT_THRESHOLD, CoverageFilter, HomeFilter, SeverityFilter, SortColumn, TableRow,
        TableSort, healthy_fold_label, is_healthy_checked, matches_filter, resolve_layout,
        should_fold_healthy, sort_rows,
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
            session_tip: None,
            card,
            sign_in: None,
            waiting_for: None,
            cancel: false,
            unreachable: None,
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
        carried_card.carried = true;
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
    }

    #[test]
    fn healthy_fold_label_pluralizes() {
        assert_eq!(healthy_fold_label(1), "1 healthy cluster");
        assert_eq!(healthy_fold_label(5), "5 healthy clusters");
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
        assert!(matches_filter(&a, &by_name, None));
        assert!(matches_filter(&b, &by_name, None));
        assert!(!matches_filter(&c, &by_name, None));

        // Set filter restricts to members.
        let set_members = vec!["ctx-a".to_owned(), "ctx-c".to_owned()];
        let by_set = HomeFilter {
            set: Some("subset".into()),
            ..Default::default()
        };
        assert!(matches_filter(&a, &by_set, Some(&set_members)));
        assert!(!matches_filter(&b, &by_set, Some(&set_members)));
        assert!(matches_filter(&c, &by_set, Some(&set_members)));

        // Severity filter.
        let problems_only = HomeFilter {
            severity: SeverityFilter::Problems,
            ..Default::default()
        };
        assert!(!matches_filter(&a, &problems_only, None));
        assert!(matches_filter(&b, &problems_only, None));
        assert!(matches_filter(&c, &problems_only, None));

        let crit_only = HomeFilter {
            severity: SeverityFilter::Critical,
            ..Default::default()
        };
        assert!(matches_filter(&b, &crit_only, None));
        assert!(!matches_filter(&c, &crit_only, None));

        let healthy_only = HomeFilter {
            severity: SeverityFilter::Healthy,
            ..Default::default()
        };
        assert!(matches_filter(&a, &healthy_only, None));
        assert!(!matches_filter(&b, &healthy_only, None));
        assert!(!matches_filter(&d, &healthy_only, None));

        // Coverage filter.
        let unchecked = HomeFilter {
            coverage: CoverageFilter::Unchecked,
            ..Default::default()
        };
        assert!(!matches_filter(&a, &unchecked, None));
        assert!(matches_filter(&d, &unchecked, None));
        assert!(matches_filter(&e, &unchecked, None));

        let sign_in_only = HomeFilter {
            coverage: CoverageFilter::SignIn,
            ..Default::default()
        };
        assert!(!matches_filter(&d, &sign_in_only, None));
        assert!(matches_filter(&e, &sign_in_only, None));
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
