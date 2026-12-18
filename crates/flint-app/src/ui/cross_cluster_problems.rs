//! The ranked problem list shared by Home and the set dashboard.

// module-tests: cross_cluster_problems_tests.rs

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::display::ClusterNames;
use flint_core::problem_list::{self, ClusterInput, MAX_PROBLEM_ROWS};
use flint_core::problems::{
    ProblemKind, ProblemReason, ProblemSeverity, ProblemSubject, WorkloadKind,
};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::{SignedDuration, Timestamp};

use super::super::focus::AfterMove;
use super::super::registry::{
    self, OpenCrossClusterProblem, OpenObject, RecordObject, RecordProblemRow, ToggleHomeProblems,
};
use super::FeedId;
use super::cleaned;
use super::cluster_card::{CardState, ClusterCard};
use super::overview::{OpenScope, object_label, subject_label, subject_parts};

#[derive(Clone, Debug, Default, PartialEq)]
pub(in crate::ui) struct CrossClusterProblems {
    rows: Vec<Row>,
    total: usize,
    /// Individual problems before grouping by controller or limiting the visible rows.
    critical: usize,
    warnings: usize,
    covered: usize,
    home_coverage: Option<crate::ui::home::FleetCoverage>,
    not_covered: CoverageNote,
    /// Clusters with problem data of which some kinds could not be read, in name order.
    partial: CoverageNote,
    /// Whether the list offers to show every row, as Home does, and not only the top
    /// [`MAX_PROBLEM_ROWS`].
    expandable: bool,
    /// Every row is shown, with [`Self::expandable`].
    expanded: bool,
    /// The focus of the button that shows every row, kept as the rows' are.
    view_all_handle: Option<FocusHandle>,
    /// [`Self::workload_groups`], worked out once from `rows` when the list is built.
    groups: Arc<[WorkloadGroup]>,
}

/// The Deployment, StatefulSet or DaemonSet a problem row names: a fleet action from Home acts
/// on it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::ui) struct ProblemWorkload {
    pub kind: WorkloadKind,
    pub namespace: String,
    pub name: String,
}

impl ProblemWorkload {
    /// The workload `row` names, as it opens it: the row's own subject, or the controller a row
    /// of several problems groups under. A row about one pod names no workload. With it, the
    /// workload's uid when the row's subject is that workload and its uid is known.
    fn of(row: &problem_list::ProblemRow) -> Option<(Self, Option<String>)> {
        let (_, _, namespace, _) = subject_parts(&row.subject);
        let workload = match (&row.owner, &row.subject) {
            (Some(owner), _) if row.count > 1 => Self {
                kind: workload_kind(&owner.group, &owner.kind)?,
                namespace: namespace.to_owned(),
                name: owner.name.clone(),
            },
            (_, ProblemSubject::Workload { kind, name, .. }) => Self {
                kind: *kind,
                namespace: namespace.to_owned(),
                name: name.clone(),
            },
            _ => return None,
        };
        let uid = match &row.subject {
            ProblemSubject::Workload {
                kind, name, uid, ..
            } if *kind == workload.kind && *name == workload.name => {
                uid.clone().filter(|uid| !uid.is_empty())
            }
            _ => None,
        };
        (!workload.namespace.is_empty() && !workload.name.is_empty()).then_some((workload, uid))
    }

    /// Its kind's plural, in the `apps` group.
    pub fn plural(&self) -> &'static str {
        workload_plural(self.kind)
    }

    /// "Deployment demo/web".
    pub fn label(&self) -> String {
        object_label(self.kind_name(), &self.namespace, &self.name)
    }

    /// Its Kubernetes kind: "Deployment".
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            WorkloadKind::Deployment => "Deployment",
            WorkloadKind::StatefulSet => "StatefulSet",
            WorkloadKind::DaemonSet => "DaemonSet",
        }
    }
}

/// The `apps` plural of a workload kind.
pub(in crate::ui) fn workload_plural(kind: WorkloadKind) -> &'static str {
    match kind {
        WorkloadKind::Deployment => "deployments",
        WorkloadKind::StatefulSet => "statefulsets",
        WorkloadKind::DaemonSet => "daemonsets",
    }
}

/// The workload kind a plural names, if it names one.
pub(in crate::ui) fn workload_of_plural(plural: &str) -> Option<WorkloadKind> {
    [
        WorkloadKind::Deployment,
        WorkloadKind::StatefulSet,
        WorkloadKind::DaemonSet,
    ]
    .into_iter()
    .find(|kind| workload_plural(*kind) == plural)
}

/// A controller of the `apps` group a fleet action can act on.
fn workload_kind(group: &str, kind: &str) -> Option<WorkloadKind> {
    match (group, kind) {
        ("apps", "Deployment") => Some(WorkloadKind::Deployment),
        ("apps", "StatefulSet") => Some(WorkloadKind::StatefulSet),
        ("apps", "DaemonSet") => Some(WorkloadKind::DaemonSet),
        _ => None,
    }
}

/// An owner Record follows that no fleet action acts on: a Job or a ReplicaSet.
fn recorded_owner_kind(group: &str, kind: &str) -> Option<&'static str> {
    match (group, kind) {
        ("batch", "Job") => Some("Job"),
        ("apps", "ReplicaSet") => Some("ReplicaSet"),
        _ => None,
    }
}

/// A workload with a problem row on several clusters, and each of those clusters as the list
/// shows it, in the list's order.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::ui) struct WorkloadGroup {
    pub workload: ProblemWorkload,
    pub on: Vec<WorkloadOn>,
}

/// One cluster of a [`WorkloadGroup`]: the context, the server its row was read from, the feed
/// its card was read from, and the workload's uid there when a row of it says it.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::ui) struct WorkloadOn {
    pub cluster: String,
    pub server: Option<String>,
    pub feed: Option<FeedId>,
    /// The uid of the first of its rows that names one: a fleet action's review there is bound
    /// to it, so the same name deleted and created again is refused.
    pub uid: Option<String>,
}

/// One problem row across watched clusters, in severity order, for the problem picker and
/// Next / Previous Problem navigation.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::ui) struct ProblemItem {
    pub action: OpenCrossClusterProblem,
    pub cluster: String,
    pub object: String,
    pub severity: ProblemSeverity,
    pub details: String,
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    open: OpenObject,
    /// Record for the workload or pod the row names, on the server its card was read from.
    record: Option<RecordObject>,
    /// The workload it names, if any, and its uid when the row says it.
    workload: Option<(ProblemWorkload, Option<String>)>,
    feed: Option<FeedId>,
    cluster: String,
    object: String,
    kind: ProblemKind,
    /// The container a row of a bare pod is about: two of one pod are two rows.
    container: Option<String>,
    /// The row's focus and where it scrolls to, so the keyboard can bring it into view. Set by
    /// [`CrossClusterProblems::with_focus`].
    handle: Option<FocusHandle>,
    severity: ProblemSeverity,
    summary: &'static str,
    reason: Option<&'static str>,
    age: String,
    count: usize,
}

impl Row {
    fn new(row: problem_list::ProblemRow, card: &ClusterCard) -> Self {
        let workload = ProblemWorkload::of(&row);
        let record = record_of(
            &row,
            workload.as_ref().map(|(w, uid)| (w, uid.as_deref())),
            (&card.server, card.definition, card.fingerprint),
        );
        let scope = OpenScope {
            cluster: row.cluster,
            server: (!card.server.is_empty()).then(|| card.server.clone()),
        };
        let (kind, _, namespace, name) = subject_parts(&row.subject);
        let grouped = row.owner.is_some() && row.count > 1;
        let (object, open) = match row.owner {
            Some(owner) if row.count > 1 => {
                let qualifier = if owner.group.is_empty() {
                    "v1"
                } else {
                    &owner.group
                };
                let kind = format!("{}.{qualifier}", owner.kind);
                (
                    object_label(&owner.kind, namespace, &owner.name),
                    scope.object(kind, namespace, &owner.name),
                )
            }
            _ => (
                subject_label(&row.subject),
                scope.object(kind.to_owned(), namespace, name),
            ),
        };
        Self {
            cluster: cleaned(&card.shown),
            object,
            open,
            record,
            workload,
            kind: row.kind,
            container: match (&row.subject, grouped) {
                (ProblemSubject::Container { container, .. }, false) => Some(container.clone()),
                _ => None,
            },
            handle: None,
            feed: card.feed.clone(),
            severity: row.severity,
            summary: row.summary,
            reason: row.reason.map(ProblemReason::as_str),
            age: row.age.map_or_else(|| "Unknown age".to_owned(), age),
            count: row.count,
        }
    }

    fn severity(&self) -> &'static str {
        match self.severity {
            ProblemSeverity::Critical => "Critical",
            ProblemSeverity::Warning => "Warning",
        }
    }

    fn details(&self) -> String {
        let mut text = format!("{} · {} · {}", self.severity(), self.summary, self.age);
        if let Some(reason) = self.reason {
            text.push_str(&format!(" · {reason}"));
        }
        if matches!(self.kind, ProblemKind::ExternalSecrets(..)) && self.count > 0 {
            text.push_str(&format!(" · {} affected", self.count));
        } else if self.count > 1 {
            text.push_str(&format!(" · {} problems", self.count));
        }
        text
    }
}

/// Record for what `row` is about: the workload it names; else, for a row grouping several
/// problems under a Job or ReplicaSet, that owner; else a pod or Job it is about alone. Bound to
/// `server`, `definition` and `fingerprint`, what the row's card was read from, and to the uid
/// the row read the object with: a card read before its definition was known (0), or an object
/// whose uid the row does not say (an owner seen only by name), records nothing, since a
/// recording by name would follow whatever takes the name next.
fn record_of(
    row: &problem_list::ProblemRow,
    workload: Option<(&ProblemWorkload, Option<&str>)>,
    (server, definition, fingerprint): (&str, u64, u64),
) -> Option<RecordObject> {
    if definition == 0 || fingerprint == 0 {
        return None;
    }
    let (_, shown, namespace, name) = subject_parts(&row.subject);
    let grouped_under = row
        .owner
        .as_ref()
        .filter(|_| row.count > 1)
        .and_then(|owner| Some((recorded_owner_kind(&owner.group, &owner.kind)?, &owner.name)));
    let (kind, namespace, name, uid) = match (workload, grouped_under) {
        (Some((w, uid)), _) => (w.kind_name(), w.namespace.as_str(), w.name.as_str(), uid),
        // The owner is known by name only.
        (None, Some(_)) => return None,
        (None, None) if row.count <= 1 && matches!(shown, "Pod" | "Job") => {
            (shown, namespace, name, subject_uid(&row.subject))
        }
        (None, None) => return None,
    };
    let uid = uid.filter(|uid| !uid.is_empty())?;
    (!server.is_empty() && !namespace.is_empty() && !name.is_empty()).then(|| RecordObject {
        cluster: row.cluster.clone(),
        server: server.to_owned(),
        definition,
        fingerprint,
        kind: kind.to_owned(),
        namespace: namespace.to_owned(),
        name: name.to_owned(),
        uid: uid.to_owned(),
    })
}

/// The uid of the pod or Job `subject` is about, when it says.
fn subject_uid(subject: &ProblemSubject) -> Option<&str> {
    match subject {
        ProblemSubject::Container { pod_uid, .. } => pod_uid.as_deref(),
        ProblemSubject::Pod { uid, .. } | ProblemSubject::Job { uid, .. } => uid.as_deref(),
        _ => None,
    }
}

/// [`CrossClusterProblems::workload_groups`] of `rows`, in one pass: each workload and each of
/// its clusters is looked up by key, not by scanning the groups.
fn workload_groups(rows: &[Row]) -> Vec<WorkloadGroup> {
    let mut groups: Vec<WorkloadGroup> = Vec::new();
    let mut index: HashMap<&ProblemWorkload, usize> = HashMap::new();
    let mut seen: HashMap<(usize, &str), usize> = HashMap::new();
    for row in rows {
        let (Some((workload, uid)), Some(cluster)) = (&row.workload, &row.open.cluster) else {
            continue;
        };
        let group = *index.entry(workload).or_insert_with(|| {
            groups.push(WorkloadGroup {
                workload: workload.clone(),
                on: Vec::new(),
            });
            groups.len() - 1
        });
        match seen.get(&(group, cluster.as_str())) {
            // A cluster with two rows about it (a stuck rollout and its crashing pods) is one
            // cluster of the group, bound to the first uid its rows say.
            Some(&at) => {
                let on = &mut groups[group].on[at];
                if on.uid.is_none() {
                    on.uid = uid.clone();
                }
            }
            None => {
                let on = &mut groups[group].on;
                seen.insert((group, cluster.as_str()), on.len());
                on.push(WorkloadOn {
                    cluster: cluster.clone(),
                    server: row.open.server.clone(),
                    feed: row.feed.clone(),
                    uid: uid.clone(),
                });
            }
        }
    }
    groups.retain(|group| group.on.len() > 1);
    groups
}

fn age(age: SignedDuration) -> String {
    let seconds = age.as_secs();
    match seconds {
        ..=0 => "now".to_owned(),
        1..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

/// Keep the context keys for view state and the card labels for display.
#[derive(Clone, Debug, Default, PartialEq)]
struct CoverageNote {
    contexts: Vec<String>,
    text: Option<String>,
}

impl CrossClusterProblems {
    pub fn build<'a>(
        cards: impl IntoIterator<Item = (&'a str, Option<&'a ClusterCard>)>,
        now: Timestamp,
    ) -> Self {
        Self::build_with_names(cards, now, &ClusterNames::default())
    }

    /// Home can be waiting for a watched cluster's first card.
    pub fn build_with_names<'a>(
        cards: impl IntoIterator<Item = (&'a str, Option<&'a ClusterCard>)>,
        now: Timestamp,
        names: &ClusterNames,
    ) -> Self {
        let cards: HashMap<_, _> = cards.into_iter().collect();
        let mut critical = 0;
        let inputs = cards.iter().map(|(&cluster, card)| {
            match card.and_then(|card| card.problems.as_deref()) {
                Some(problems) => {
                    critical += problems
                        .iter()
                        .filter(|p| p.severity() == ProblemSeverity::Critical)
                        .count();
                    ClusterInput::Covered { cluster, problems }
                }
                None => ClusterInput::NoData { cluster },
            }
        });
        let mut partial: Vec<String> = cards
            .iter()
            .filter(|(_, card)| {
                card.is_some_and(|card| {
                    card.problems.is_some() && (card.state != CardState::Live || !card.complete)
                })
            })
            .map(|(&cluster, _)| cluster.to_owned())
            .collect();
        partial.sort_unstable();
        let list = problem_list::build_capped(inputs, now, usize::MAX);
        let note = |label: &str, contexts: Vec<String>| {
            let text = (!contexts.is_empty()).then(|| {
                let shown: Vec<_> = contexts
                    .iter()
                    .map(|cluster| match cards[cluster.as_str()] {
                        Some(card) => cleaned(&card.shown),
                        None => cleaned(&names.exact(cluster)),
                    })
                    .collect();
                format!("{label}: {}", shown.join(", "))
            });
            CoverageNote { contexts, text }
        };
        let rows: Vec<Row> = list
            .rows
            .into_iter()
            .map(|row| {
                let card = cards[row.cluster.as_str()].expect("a row has a card");
                Row::new(row, card)
            })
            .collect();
        Self {
            partial: note("Partly checked", partial),
            expandable: false,
            expanded: false,
            view_all_handle: None,
            groups: workload_groups(&rows).into(),
            rows,
            total: list.total,
            critical,
            warnings: list.total_problems - critical,
            covered: list.covered_clusters,
            home_coverage: None,
            not_covered: note("Not covered", list.not_covered),
        }
    }

    /// The list offers to show every row past the top [`MAX_PROBLEM_ROWS`], and shows them all
    /// while `expanded`.
    pub fn expandable(mut self, expanded: bool) -> Self {
        self.expandable = true;
        self.expanded = expanded;
        self
    }

    pub fn problem_counts(&self) -> (usize, usize) {
        (self.critical, self.warnings)
    }

    pub fn warnings_hidden(&self) -> bool {
        self.warnings > 0
            && !self
                .shown()
                .iter()
                .any(|row| row.severity == ProblemSeverity::Warning)
    }

    /// The rows drawn: all of them when expanded, else the top [`MAX_PROBLEM_ROWS`].
    fn shown(&self) -> &[Row] {
        let shown = if self.expandable && self.expanded {
            self.rows.len()
        } else {
            self.rows.len().min(MAX_PROBLEM_ROWS)
        };
        &self.rows[..shown]
    }

    /// Gives each row the focus handle of the same problem in `previous`, or a new one, so a row
    /// keeps its focus across refreshes.
    pub fn with_focus(mut self, previous: &Self, cx: &mut App) -> Self {
        self.view_all_handle = Some(
            previous
                .view_all_handle
                .clone()
                .unwrap_or_else(|| cx.focus_handle()),
        );
        let old: HashMap<_, _> = previous
            .rows
            .iter()
            .filter_map(|row| Some((row.id(), row.handle.clone()?)))
            .collect();
        for row in &mut self.rows {
            row.handle = Some(
                old.get(&row.id())
                    .cloned()
                    .unwrap_or_else(|| cx.focus_handle()),
            );
        }
        self
    }

    /// The row focus is in, by its handle, if any.
    pub fn focused_row(&self, window: &Window, cx: &App) -> Option<FocusHandle> {
        self.shown()
            .iter()
            .filter_map(|row| row.handle.clone())
            .find(|handle| handle.contains_focused(window, cx))
    }

    /// Whether the row `held` (a handle from [`Self::focused_row`] of `previous`) is gone from
    /// this list.
    pub fn dropped_row_held(&self, previous: &Self, held: &FocusHandle) -> bool {
        let now: std::collections::HashSet<_> = self.shown().iter().map(Row::id).collect();
        previous
            .shown()
            .iter()
            .any(|row| row.handle.as_ref() == Some(held) && !now.contains(&row.id()))
    }

    /// The focus handle of the `index`th row, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn handle_for_test(&self, index: usize) -> FocusHandle {
        self.rows[index].handle.clone().expect("rows have handles")
    }

    /// The element id of the `index`th row, for tests.
    #[cfg(test)]
    fn row_id(&self, index: usize) -> String {
        self.rows[index].id()
    }

    pub fn contains(&self, action: &OpenCrossClusterProblem) -> bool {
        self.shown().iter().any(|row| {
            row.open == action.object
                && action
                    .feed
                    .as_ref()
                    .is_none_or(|feed| row.feed.as_ref() == Some(feed))
        })
    }

    /// Whether `action` matches any problem row in this list (shown or beyond the collapsed cap).
    pub fn contains_any(&self, action: &OpenCrossClusterProblem) -> bool {
        self.rows.iter().any(|row| {
            row.open == action.object
                && action
                    .feed
                    .as_ref()
                    .is_none_or(|feed| row.feed.as_ref() == Some(feed))
        })
    }

    /// Every problem row across watched clusters, in severity order.
    pub fn items(&self) -> Vec<ProblemItem> {
        self.rows
            .iter()
            .map(|row| ProblemItem {
                action: OpenCrossClusterProblem {
                    object: row.open.clone(),
                    feed: row.feed.clone(),
                },
                cluster: row.cluster.clone(),
                object: row.object.clone(),
                severity: row.severity,
                details: row.details(),
            })
            .collect()
    }

    /// Each workload that has a problem row on more than one cluster, with those clusters in the
    /// list's order, the worst first. Every row counts, shown or not: the plan names every
    /// cluster before anything runs. Worked out when the list is built, not on each call.
    pub fn workload_groups(&self) -> &[WorkloadGroup] {
        &self.groups
    }

    /// Whether every cluster in scope was read in full, so an empty list means none.
    fn fully_checked(&self) -> bool {
        self.covered > 0 && self.not_covered.contexts.is_empty() && self.partial.contexts.is_empty()
    }

    pub fn with_home_coverage(mut self, coverage: crate::ui::home::FleetCoverage) -> Self {
        self.home_coverage = Some(coverage);
        self
    }

    fn status(&self) -> String {
        let shown = self.shown().len();
        if shown < self.total {
            format!("Showing {shown} of {} problem rows.", self.total)
        } else if self.total > 0 {
            format!(
                "{} problem {}.",
                self.total,
                if self.total == 1 { "row" } else { "rows" }
            )
        } else if self.fully_checked() {
            "No problems found.".to_owned()
        } else if self.covered > 0 {
            "No problems in the parts that could be checked.".to_owned()
        } else if let Some(coverage) = self.home_coverage.as_ref() {
            coverage.no_problem_data()
        } else {
            "Problem data is unavailable.".to_owned()
        }
    }

    /// The button that shows every row or only the top ones, when there are more than the top.
    fn view_all(&self, theme: &Theme) -> Option<impl IntoElement> {
        if !self.expandable || self.rows.len() <= MAX_PROBLEM_ROWS {
            return None;
        }
        let label = if self.expanded {
            format!("Show only the top {MAX_PROBLEM_ROWS}")
        } else {
            format!("View all {} problem rows", self.rows.len())
        };
        Some(
            div().text_xs().text_color(theme.muted_foreground).child(
                Button::new("cross-cluster-problems-view-all")
                    .xsmall()
                    .ghost()
                    .label(label)
                    .on_click(registry::on_click(ToggleHomeProblems)),
            ),
        )
    }

    /// The list, with no scrolling to a row the keyboard reaches.
    #[cfg(test)]
    pub fn render(&self, focus: &FocusHandle, theme: &Theme) -> impl IntoElement {
        self.render_scrolling(focus, &ScrollHandle::new(), theme).0
    }

    /// The list, and what scrolls the row that has focus into view in `scroll`, for the view
    /// to run after Up and Down: they move focus without scrolling.
    pub fn render_scrolling(
        &self,
        focus: &FocusHandle,
        scroll: &ScrollHandle,
        theme: &Theme,
    ) -> (AnyElement, AfterMove) {
        self.render_with_anchors(focus, scroll, theme, None)
    }

    /// Home links its counts to the first row of each severity.
    pub fn render_with_anchors(
        &self,
        focus: &FocusHandle,
        scroll: &ScrollHandle,
        theme: &Theme,
        anchors: Option<(ScrollAnchor, ScrollAnchor)>,
    ) -> (AnyElement, AfterMove) {
        let (mut critical, mut warning) = anchors.unzip();
        let mut reveal = Vec::new();
        let rows: Vec<_> = self
            .shown()
            .iter()
            .map(|row| {
                let anchor = match row.severity {
                    ProblemSeverity::Critical => critical.take(),
                    ProblemSeverity::Warning => warning.take(),
                }
                .unwrap_or_else(|| ScrollAnchor::for_handle(scroll.clone()));
                reveal.extend(row.handle.clone().map(|handle| (handle, anchor.clone())));
                row.render(focus, theme, anchor)
            })
            .collect();
        // The button under the rows scrolls into view as they do.
        let view_all = self.view_all(theme).map(|button| {
            let anchor = ScrollAnchor::for_handle(scroll.clone());
            reveal.extend(
                self.view_all_handle
                    .clone()
                    .map(|handle| (handle, anchor.clone())),
            );
            div()
                .id("cross-cluster-problems-view-all-block")
                .when_some(self.view_all_handle.as_ref(), |el, handle| {
                    el.track_focus(handle)
                })
                .anchor_scroll(Some(anchor))
                .child(button)
        });
        let reveal: AfterMove = Rc::new(move |window, cx| {
            for (handle, anchor) in &reveal {
                if handle.contains_focused(window, cx) {
                    anchor.scroll_to(window, cx);
                }
            }
        });
        let list = v_flex()
            .id("cross-cluster-problems")
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_1()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Problems across clusters"),
            )
            .child(note(
                "cross-cluster-problem-status",
                self.status(),
                theme.muted_foreground,
            ))
            .when_some(self.not_covered.text.clone(), |el, coverage| {
                el.child(note(
                    "cross-cluster-problem-coverage",
                    coverage,
                    theme.warning,
                ))
            })
            .when_some(self.partial.text.clone(), |el, partly| {
                el.child(note("cross-cluster-problem-partial", partly, theme.warning))
            })
            .children(rows)
            .children(view_all)
            .test_support()
            .into_any_element();
        (list, reveal)
    }
}

fn note(id: &'static str, text: String, color: Hsla) -> impl IntoElement {
    div()
        .id(id)
        .aria_label(text.clone())
        .text_xs()
        .text_color(color)
        .child(text)
        .test_support()
}

impl Row {
    /// The element id, from what the row is about and not its rank, so keyboard focus stays
    /// with the same problem when the list refreshes and never passes to the next one.
    fn id(&self) -> String {
        let open = &self.open;
        let kind = format!("{:?}", self.kind);
        // Each field after its length, so no two rows share an id whatever the names hold.
        let fields = [
            open.cluster.as_deref().unwrap_or_default(),
            &kind,
            &open.kind,
            open.namespace.as_deref().unwrap_or_default(),
            &open.name,
            self.container.as_deref().unwrap_or_default(),
        ];
        let mut id = String::from("cross-cluster-problem");
        for field in fields {
            id.push_str(&format!("-{}:{field}", field.len()));
        }
        id
    }
}

impl Row {
    fn render(&self, focus: &FocusHandle, theme: &Theme, anchor: ScrollAnchor) -> impl IntoElement {
        let details = self.details();
        let color = crate::ui::theme::severity_color(Some(self.severity), theme);
        let id = self.id();
        let mut button = Button::new(id.clone());
        if let Some(handle) = &self.handle {
            button = button.track_focus(handle);
        }
        let button = button
            .accessibility_label(format!(
                "Open {} on {}. {details}",
                self.object, self.cluster
            ))
            .ghost()
            .w_full()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .text_xs()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_color(theme.muted_foreground)
                                    .child(self.cluster.clone()),
                            )
                            .child(div().truncate().child(self.object.clone())),
                    )
                    .child(div().truncate().text_color(color).child(details)),
            )
            .on_click(registry::on_click_in(
                focus.clone(),
                OpenCrossClusterProblem {
                    object: self.open.clone(),
                    feed: self.feed.clone(),
                },
            ));
        let record_action = self.record.clone();
        let record = self.record.clone().map(|record| {
            Button::new(format!("{id}-record"))
                .accessibility_label(format!("Record {} on {}", self.object, self.cluster))
                .xsmall()
                .ghost()
                .label("Record")
                // Down and Up move between the rows, not onto their buttons.
                .tab_stop(false)
                .tooltip("Keep its logs, events and usage on this computer while Flint runs (R)")
                .on_click(registry::on_click_in(focus.clone(), record))
        });
        h_flex()
            .id(format!("{id}-row"))
            .when_some(record_action, |el, record| {
                let target = focus.clone();
                el.key_context(registry::PROBLEM_ROW).on_action(
                    move |_: &RecordProblemRow, window, cx| {
                        if let Err(e) = registry::dispatch_in(&target, &record, window, cx) {
                            registry::report_refusal(&e, cx);
                        }
                    },
                )
            })
            .w_full()
            .min_w_0()
            .gap_1()
            .anchor_scroll(Some(anchor))
            .child(div().flex_1().min_w_0().child(button))
            .children(record)
    }
}

#[cfg(any(test, feature = "automation"))]
impl CrossClusterProblems {
    pub fn view_state(&self) -> super::super::view_state::CrossClusterProblemsState {
        use super::super::view_state::{CrossClusterProblemState, CrossClusterProblemsState};
        CrossClusterProblemsState {
            rows: self
                .shown()
                .iter()
                .map(|row| CrossClusterProblemState {
                    id: row.id(),
                    cluster: row
                        .open
                        .cluster
                        .clone()
                        .expect("a problem row names its cluster"),
                    object: row.object.clone(),
                    severity: row.severity(),
                    summary: row.summary,
                    reason: row.reason,
                    age: row.age.clone(),
                    count: row.count,
                    recordable: row.record.is_some(),
                })
                .collect(),
            total: self.total,
            not_covered: self.not_covered.contexts.clone(),
            partial: self.partial.contexts.clone(),
            expanded: self.expanded,
            status: self.status(),
        }
    }
}

#[cfg(test)]
#[path = "cross_cluster_problems_tests.rs"]
mod tests;
