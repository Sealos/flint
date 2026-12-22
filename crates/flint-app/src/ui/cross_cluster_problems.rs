//! The ranked problem list shared by Home and the set dashboard.

// module-tests: cross_cluster_problems_tests.rs

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use flint_core::alerts::Alert;
use flint_core::display::ClusterNames;
use flint_core::problem_list::{self, ClusterInput, MAX_PROBLEM_ROWS, ProblemEntry};
use flint_core::problems::{
    ProblemKind, ProblemOwner, ProblemReason, ProblemSeverity, ProblemSubject, WorkloadKind,
};
use flint_core::{LogSubject, LogTarget, PodSet, WorkloadTarget};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{IconName, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::{SignedDuration, Timestamp};

use super::super::focus::AfterMove;
use super::super::registry::{
    self, OpenCrossClusterProblem, OpenObject, RecordObject, RecordProblemRow, ShowProblemRowMenu,
    ShowRowMenu, ToggleHomeProblems,
};
use super::FeedId;
use super::cleaned;
use super::cluster_card::{CardState, ClusterCard, ReadPhase};
use super::overview::{OpenScope, object_label, subject_label, subject_parts, with_suppressed};
use crate::ui::alert_center::inbox::suppressions::show_button;

#[derive(Clone, Debug, Default, PartialEq)]
pub(in crate::ui) struct CrossClusterProblems {
    rows: Vec<Row>,
    entries: Vec<Entry>,
    /// Individual problems before grouping by controller or limiting the visible rows.
    critical: usize,
    warnings: usize,
    /// Current problems of the covered clusters that suppressions hide from all of the above.
    suppressed: usize,
    covered: usize,
    home_coverage: Option<crate::ui::home::FleetCoverage>,
    not_covered: CoverageNote,
    only_starting: bool,
    /// Clusters with problem data of which some kinds could not be read, in name order.
    partial: CoverageNote,
    /// Whether the list offers to show every row, as Home does, and not only the top
    /// [`MAX_PROBLEM_ROWS`].
    expandable: bool,
    /// Every row is shown, with [`Self::expandable`].
    expanded: bool,
    /// The focus of the button that shows every row, kept as the rows' are.
    view_all_handle: Option<FocusHandle>,
    /// The focus of the button that shows what is suppressed.
    suppressed_handle: Option<FocusHandle>,
    /// [`Self::workload_groups`], worked out once from `rows` when the list is built.
    groups: Arc<[WorkloadGroup]>,
}

#[derive(Clone, Debug, PartialEq)]
enum Entry {
    Single(usize),
    Group(Header),
}

#[derive(Clone, Debug, PartialEq)]
struct Header {
    id: String,
    object: String,
    coverage: String,
    members: Vec<usize>,
    expanded: bool,
    handle: Option<FocusHandle>,
}

impl Header {
    fn render(
        &self,
        first: &Row,
        focus: &FocusHandle,
        theme: &Theme,
        anchor: ScrollAnchor,
    ) -> AnyElement {
        let title = format!("{} · {}", self.object, self.coverage);
        let details = format!("{} · {}", first.severity(), first.kind.summary());
        let label = format!("{title}. {details}");
        let mut button = Button::new(self.id.clone())
            .ghost()
            .max_w_full()
            .icon(if self.expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .accessibility_label(format!(
                "{} {label}",
                if self.expanded { "Collapse" } else { "Expand" }
            ))
            .tooltip(label)
            .child(
                v_flex()
                    .min_w_0()
                    .text_xs()
                    .child(div().truncate().child(title))
                    .child(
                        div()
                            .truncate()
                            .text_color(crate::ui::theme::severity_color(
                                Some(first.severity),
                                theme,
                            ))
                            .child(details),
                    ),
            )
            .on_click(registry::on_click_in(
                focus.clone(),
                registry::ToggleProblemGroup {
                    row: self.id.clone(),
                },
            ));
        if let Some(handle) = &self.handle {
            button = button.track_focus(handle);
        }
        div()
            .id(format!("{}-row", self.id))
            .min_w_0()
            .anchor_scroll(Some(anchor))
            .child(button)
            .into_any_element()
    }
}

impl Entry {
    fn new(entry: ProblemEntry, rows: &[Row]) -> Self {
        match entry {
            ProblemEntry::Single(index) => Self::Single(index),
            ProblemEntry::Group {
                kind,
                namespace,
                name,
                members,
                watched,
            } => {
                let problem = rows[members[0]].kind;
                let id = format!(
                    "problem-group-{problem:?}-{kind:?}-{}:{namespace}-{name}",
                    namespace.len()
                );
                Self::Group(Header {
                    id,
                    object: ProblemWorkload {
                        kind,
                        namespace,
                        name,
                    }
                    .label(),
                    coverage: format!("on {} of {watched} watched clusters", members.len()),
                    members,
                    expanded: false,
                    handle: None,
                })
            }
        }
    }

    fn header(&self) -> Option<&Header> {
        match self {
            Self::Group(header) => Some(header),
            Self::Single(_) => None,
        }
    }

    fn header_mut(&mut self) -> Option<&mut Header> {
        match self {
            Self::Group(header) => Some(header),
            Self::Single(_) => None,
        }
    }

    fn visible_members(&self) -> &[usize] {
        match self {
            Self::Single(index) => std::slice::from_ref(index),
            Self::Group(header) if header.expanded => &header.members,
            Self::Group(_) => &[],
        }
    }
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
                kind: owner.workload_kind()?,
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

#[derive(Clone, Debug, PartialEq)]
struct Row {
    id: String,
    at_ms: Option<i64>,
    subject: ProblemSubject,
    owner: Option<ProblemOwner>,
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
    /// Where the row was last drawn, so its menu opens beside it from the keyboard. Kept with
    /// `handle`.
    bounds: RowBounds,
    /// The connection its card was read on, when that is known in full.
    read: Option<RowRead>,
    /// What its Logs open, or why it has none.
    logs: Result<LogSubject, &'static str>,
    /// The alert its problem raises: Investigate's prompt is about it, and Snooze finds it in
    /// the inbox.
    alert: Alert,
    severity: ProblemSeverity,
    summary: &'static str,
    /// The summary with its limit or condition message, cleaned for display.
    description: String,
    reason: Option<&'static str>,
    age: String,
    count: usize,
}

/// The same label and destination for a dashboard row and keyboard navigation,
/// including a controller grouping several findings and a Helm release.
pub(in crate::ui) fn problem_target(
    row: &problem_list::ProblemRow,
    server: Option<String>,
) -> (String, OpenObject) {
    let scope = OpenScope {
        cluster: row.cluster.clone(),
        server,
    };
    let (kind, _, namespace, name) = subject_parts(&row.subject);
    match &row.owner {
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
    }
}

/// The connection a row's card was read on: its server, confirmed definition and whole-definition
/// fingerprint. What a row's Logs and Investigate are bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) struct RowRead {
    pub server: String,
    pub definition: u64,
    pub fingerprint: u64,
}

impl RowRead {
    /// `None` for a card read before its connection was known in full.
    fn of(card: &ClusterCard) -> Option<Self> {
        (!card.server.is_empty() && card.definition != 0 && card.fingerprint != 0).then(|| Self {
            server: card.server.clone(),
            definition: card.definition,
            fingerprint: card.fingerprint,
        })
    }
}

/// Where a row was last drawn. Always equal to another, so a list compares by what it shows.
/// Shared, as a list is built off the main thread.
#[derive(Clone, Debug, Default)]
struct RowBounds(Arc<Mutex<Option<Bounds<Pixels>>>>);

impl RowBounds {
    fn get(&self) -> Option<Bounds<Pixels>> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, bounds: Bounds<Pixels>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(bounds);
    }
}

impl PartialEq for RowBounds {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// What a problem row's menu needs of it, taken when the menu opens.
#[derive(Clone, Debug)]
pub(in crate::ui) struct ProblemRowTarget {
    pub at_ms: Option<i64>,
    pub workload: Option<ProblemWorkload>,
    pub subject: ProblemSubject,
    pub owner: Option<ProblemOwner>,
    pub count: usize,
    pub kind: ProblemKind,
    /// The row's element id, which its menu's actions name it by.
    pub id: String,
    /// The kubeconfig context.
    pub cluster: String,
    /// The cluster as the row shows it.
    pub shown: String,
    /// The object as the row shows it.
    pub object: String,
    pub open: OpenCrossClusterProblem,
    pub record: Option<RecordObject>,
    pub read: Option<RowRead>,
    pub logs: Result<LogSubject, &'static str>,
    pub alert: Alert,
    /// Where the row was last drawn.
    pub bounds: Option<Bounds<Pixels>>,
    /// The row's focus, which its menu gives back when it closes.
    pub handle: Option<FocusHandle>,
}

impl ProblemRowTarget {
    /// Whether its Logs read one pod, which has a previous instance to read.
    pub fn has_previous(&self) -> bool {
        matches!(self.logs, Ok(LogSubject::Pod(_)))
    }
}

/// The logs kind of the controller a row groups under, when its pods can be read together.
fn log_owner_kind(group: &str, kind: &str) -> Option<flint_core::WorkloadKind> {
    use flint_core::WorkloadKind as Logs;
    Some(match (group, kind) {
        ("apps", "Deployment") => Logs::Deployment,
        ("apps", "StatefulSet") => Logs::StatefulSet,
        ("apps", "DaemonSet") => Logs::DaemonSet,
        ("apps", "ReplicaSet") => Logs::ReplicaSet,
        ("batch", "Job") => Logs::Job,
        _ => return None,
    })
}

/// What a row's Logs read: the controller a group of problems is under, else the workload, Job,
/// pod or container the row is about. By name, as every log tab reads.
fn logs_of(row: &problem_list::ProblemRow) -> Result<LogSubject, &'static str> {
    use flint_core::WorkloadKind as Logs;
    let workload = |namespace: &str, kind, name: &str| {
        LogSubject::Workload(WorkloadTarget {
            namespace: namespace.to_owned(),
            pods: PodSet::Workload {
                kind,
                name: name.to_owned(),
            },
            container: None,
        })
    };
    let (_, _, namespace, _) = subject_parts(&row.subject);
    if namespace.is_empty() {
        return Err("only pods and workloads have logs");
    }
    if let Some(owner) = row.owner.as_ref().filter(|_| row.count > 1) {
        return log_owner_kind(&owner.group, &owner.kind)
            .map(|kind| workload(namespace, kind, &owner.name))
            .ok_or("only pods and workloads have logs");
    }
    match &row.subject {
        ProblemSubject::Container { pod, container, .. } => Ok(LogSubject::Pod(LogTarget {
            namespace: namespace.to_owned(),
            pod: pod.clone(),
            container: Some(container.clone()),
        })),
        // A pod's log needs one container; the row does not say which, so its detail picks.
        ProblemSubject::Pod { .. } => Err("open the pod to pick one of its containers"),
        ProblemSubject::Workload { kind, name, .. } => Ok(workload(
            namespace,
            match kind {
                WorkloadKind::Deployment => Logs::Deployment,
                WorkloadKind::StatefulSet => Logs::StatefulSet,
                WorkloadKind::DaemonSet => Logs::DaemonSet,
            },
            name,
        )),
        ProblemSubject::Job { name, .. } => Ok(workload(namespace, Logs::Job, name)),
        _ => Err("only pods and workloads have logs"),
    }
}

/// The element id of a problem's row, from what it is about and never from its place in a list:
/// the cluster and its server, the kind of problem, and the object with its uid, or the
/// controller for a row of several. So its focus and menu follow the problem, on every view.
pub(in crate::ui) fn row_id(row: &problem_list::ProblemRow, open: &OpenObject) -> String {
    let kind = format!("{:?}", row.kind);
    let grouped = row.owner.is_some() && row.count > 1;
    let uid = (!grouped).then(|| subject_uid(&row.subject)).flatten();
    let container = row_container(row);
    // Each field after its length, so no two rows share an id whatever the names hold.
    let fields = [
        open.cluster.as_deref().unwrap_or_default(),
        open.server.as_deref().unwrap_or_default(),
        &kind,
        &open.kind,
        open.namespace.as_deref().unwrap_or_default(),
        &open.name,
        container.as_deref().unwrap_or_default(),
        uid.unwrap_or_default(),
    ];
    let mut id = String::from("cross-cluster-problem");
    for field in fields {
        id.push_str(&format!("-{}:{field}", field.len()));
    }
    id
}

/// The container a row is about: none for a row that stands for several problems.
fn row_container(row: &problem_list::ProblemRow) -> Option<String> {
    let grouped = row.owner.is_some() && row.count > 1;
    match (&row.subject, grouped) {
        (ProblemSubject::Container { container, .. }, false) => Some(container.clone()),
        _ => None,
    }
}

impl Row {
    fn new(row: problem_list::ProblemRow, card: &ClusterCard, now: Timestamp) -> Self {
        let workload = ProblemWorkload::of(&row);
        let logs = logs_of(&row);
        let alert = Alert {
            cluster: Arc::from(row.cluster.as_str()),
            key: row.alert.clone(),
            affected: u32::try_from(row.count).unwrap_or(u32::MAX),
            summary: row.summary,
        };
        let record = record_of(
            &row,
            workload.as_ref().map(|(w, uid)| (w, uid.as_deref())),
            (&card.server, card.definition, card.fingerprint),
        );
        let description = cleaned(&row.description());
        let container = row_container(&row);
        let (object, open) =
            problem_target(&row, (!card.server.is_empty()).then(|| card.server.clone()));
        let id = row_id(&row, &open);
        Self {
            id,
            at_ms: row.age.map(|age| (now - age).as_millisecond()),
            subject: row.subject.clone(),
            owner: row.owner,
            cluster: cleaned(&card.shown),
            object,
            open,
            record,
            workload,
            kind: row.kind,
            container,
            handle: None,
            bounds: RowBounds::default(),
            read: RowRead::of(card),
            logs,
            alert,
            feed: card.feed.clone(),
            severity: row.severity,
            summary: row.summary,
            description,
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
        let mut text = format!("{} · {} · {}", self.severity(), self.description, self.age);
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

/// Each workload of `rows` with the clusters it has a row on, in one pass: each workload and each
/// of its clusters is looked up by key, not by scanning the groups.
fn workloads_on(rows: &[Row]) -> Vec<WorkloadGroup> {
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
    groups
}

/// [`CrossClusterProblems::workload_groups`] of `rows`.
fn workload_groups(rows: &[Row]) -> Vec<WorkloadGroup> {
    let mut groups = workloads_on(rows);
    groups.retain(|group| group.on.len() > 1);
    groups
}

pub(in crate::ui) fn age(age: SignedDuration) -> String {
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
        let entries = list.entries();
        let rows: Vec<Row> = list
            .rows
            .into_iter()
            .map(|row| {
                let card = cards[row.cluster.as_str()].expect("a row has a card");
                Row::new(row, card, now)
            })
            .collect();
        Self {
            partial: note("Partly checked", partial),
            expandable: false,
            expanded: false,
            view_all_handle: None,
            suppressed_handle: None,
            suppressed: cards.values().flatten().map(|card| card.suppressed).sum(),
            groups: workload_groups(&rows).into(),
            entries: entries
                .into_iter()
                .map(|entry| Entry::new(entry, &rows))
                .collect(),
            rows,
            critical,
            warnings: list.total_problems - critical,
            covered: list.covered_clusters,
            home_coverage: None,
            only_starting: list
                .not_covered
                .iter()
                .all(|name| ReadPhase::of_card(cards[name.as_str()]) == ReadPhase::Starting),
            not_covered: note("Not covered", list.not_covered),
        }
    }

    /// The list of a set's dashboard, whose members need not be kept watching: a group counts
    /// its clusters, and calls none watched.
    pub fn of_set(mut self) -> Self {
        for entry in &mut self.entries {
            if let Some(header) = entry.header_mut() {
                header.coverage = header.coverage.replace(" watched clusters", " clusters");
            }
        }
        self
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

    /// How many current problems suppressions hide from the rows and [`Self::problem_counts`].
    pub fn suppressed(&self) -> usize {
        self.suppressed
    }

    /// The first row of `severity` drawn, if any is, with its focus handle.
    pub fn first_shown(&self, severity: ProblemSeverity) -> Option<Option<&FocusHandle>> {
        self.shown().iter().find_map(|entry| {
            let (index, header) = match entry {
                Entry::Single(index) => (*index, None),
                Entry::Group(header) => (header.members[0], Some(header)),
            };
            let row = &self.rows[index];
            (row.severity == severity).then_some(match header {
                Some(header) => header.handle.as_ref(),
                None => row.handle.as_ref(),
            })
        })
    }

    fn shown(&self) -> &[Entry] {
        if self.expandable && self.expanded {
            &self.entries
        } else {
            &self.entries[..self.entries.len().min(MAX_PROBLEM_ROWS)]
        }
    }

    /// The focus of the row `id`, once it has one.
    pub(in crate::ui) fn focus_of(&self, id: &str) -> Option<FocusHandle> {
        self.rows
            .iter()
            .find(|row| row.id() == id)
            .and_then(|row| row.handle.clone())
    }

    /// `button`, drawn by another view for the row `id`, with that row's menu, Record and keys.
    /// `button` alone while the list has no such row.
    pub(in crate::ui) fn with_row_actions(
        &self,
        id: &str,
        button: Button,
        focus: &FocusHandle,
    ) -> AnyElement {
        match self.rows.iter().find(|row| row.id() == id) {
            Some(row) => row
                .with_actions(button.flex_1().min_w_0(), focus, None)
                .into_any_element(),
            None => button.into_any_element(),
        }
    }

    /// Only actual cluster rows can be opened or targeted by a menu.
    fn members(&self) -> impl Iterator<Item = &Row> {
        self.shown()
            .iter()
            .flat_map(Entry::visible_members)
            .map(|&i| &self.rows[i])
    }

    /// Returns the header to focus if collapsing the group hides the focused row.
    pub(in crate::ui) fn toggle_group(
        &mut self,
        id: &str,
        window: &Window,
        cx: &App,
    ) -> Option<FocusHandle> {
        let header = self
            .entries
            .iter_mut()
            .filter_map(Entry::header_mut)
            .find(|h| h.id == id)?;
        header.expanded = !header.expanded;
        if !header.expanded
            && header
                .members
                .iter()
                .filter_map(|&i| self.rows[i].handle.as_ref())
                .any(|handle| handle.contains_focused(window, cx))
        {
            return header.handle.clone();
        }
        None
    }

    /// Gives each row the focus handle of the same problem in `previous`, or a new one, so a row
    /// keeps its focus across refreshes.
    pub fn with_focus(mut self, previous: &Self, cx: &mut App) -> Self {
        self = self.keep_focus_of(previous);
        if self.view_all_handle.is_none() {
            self.view_all_handle = Some(cx.focus_handle());
        }
        self.suppressed_handle
            .get_or_insert_with(|| cx.focus_handle());
        for header in self.entries.iter_mut().filter_map(Entry::header_mut) {
            header.handle.get_or_insert_with(|| cx.focus_handle());
        }
        for row in self.rows.iter_mut().filter(|row| row.handle.is_none()) {
            row.handle = Some(cx.focus_handle());
        }
        self
    }

    /// Gives each row the focus handle and drawn bounds of the same problem in `previous`, where
    /// it has them, and no new one: a list built where no handle can be made keeps what the
    /// list it stands in for had, so a row menu still opens beside its row and gives focus back.
    pub fn keep_focus_of(mut self, previous: &Self) -> Self {
        self.view_all_handle = self
            .view_all_handle
            .or_else(|| previous.view_all_handle.clone());
        self.suppressed_handle = self
            .suppressed_handle
            .or_else(|| previous.suppressed_handle.clone());
        let headers: HashMap<_, _> = previous
            .entries
            .iter()
            .filter_map(Entry::header)
            .map(|h| (&h.id, h))
            .collect();
        for header in self.entries.iter_mut().filter_map(Entry::header_mut) {
            if let Some(old) = headers.get(&header.id) {
                header.handle = old.handle.clone();
                header.expanded = old.expanded;
            }
        }
        let old: HashMap<_, _> = previous
            .rows
            .iter()
            .filter_map(|row| Some((row.id(), (row.handle.clone()?, row.bounds.clone()))))
            .collect();
        for row in &mut self.rows {
            if let Some((handle, bounds)) = old.get(&row.id()).cloned() {
                row.handle = Some(handle);
                row.bounds = bounds;
            }
        }
        self
    }

    fn handles(&self) -> impl Iterator<Item = &FocusHandle> {
        self.shown()
            .iter()
            .filter_map(Entry::header)
            .filter_map(|h| h.handle.as_ref())
            .chain(self.members().filter_map(|row| row.handle.as_ref()))
    }

    pub fn focused_row(&self, window: &Window, cx: &App) -> Option<FocusHandle> {
        self.handles()
            .find(|handle| handle.contains_focused(window, cx))
            .cloned()
    }

    /// Whether `focus` is a problem's own row, which has a menu.
    pub fn is_row(&self, focus: &FocusHandle) -> bool {
        self.rows
            .iter()
            .any(|row| row.handle.as_ref() == Some(focus))
    }

    /// Handles follow their stable row or group id across refreshes.
    pub fn dropped_row_held(&self, previous: &Self, held: &FocusHandle) -> bool {
        previous.handles().any(|h| h == held) && !self.handles().any(|h| h == held)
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

    /// The element ids of the rows drawn.
    pub fn row_ids(&self) -> Vec<String> {
        self.members().map(Row::id).collect()
    }

    /// What the menu of the row drawn as `id` needs, if it is drawn.
    pub fn row_target(&self, id: &str) -> Option<ProblemRowTarget> {
        let row = self.members().find(|row| row.id() == id)?;
        Some(ProblemRowTarget {
            at_ms: row.at_ms,
            // A single failing pod can also compare its known controller.
            workload: row.workload.as_ref().map(|(w, _)| w.clone()).or_else(|| {
                let owner = row.owner.as_ref()?;
                Some(ProblemWorkload {
                    kind: owner.workload_kind()?,
                    namespace: subject_parts(&row.subject).2.to_owned(),
                    name: owner.name.clone(),
                })
            }),
            owner: row.owner.clone(),
            count: row.count,
            subject: row.subject.clone(),
            kind: row.kind,
            id: id.to_owned(),
            cluster: row.open.cluster.clone()?,
            shown: row.cluster.clone(),
            object: row.object.clone(),
            open: row.open_action(),
            record: row.record.clone(),
            read: row.read.clone(),
            logs: row.logs.clone(),
            alert: row.alert.clone(),
            bounds: row.bounds.get(),
            handle: row.handle.clone(),
        })
    }

    /// Each cluster with a row whose logs are `subject`, and what that row was read on: every
    /// row in the list, also those in a collapsed group or past the rows drawn.
    pub fn reads_of<'a>(
        &'a self,
        subject: &'a LogSubject,
    ) -> impl Iterator<Item = (flint_core::ClusterId, Option<RowRead>)> + 'a {
        self.rows
            .iter()
            .filter(move |row| row.logs.as_ref().ok() == Some(subject))
            .filter_map(|row| Some((row.open.cluster.clone()?, row.read.clone())))
    }

    pub fn contains(&self, action: &OpenCrossClusterProblem) -> bool {
        self.members().any(|row| {
            row.open == action.object
                && action
                    .feed
                    .as_ref()
                    .is_none_or(|feed| row.feed.as_ref() == Some(feed))
        })
    }

    /// Each workload that has a problem row on more than one cluster, with those clusters in the
    /// list's order, the worst first. Every row counts, shown or not: the plan names every
    /// cluster before anything runs. Worked out when the list is built, not on each call.
    pub fn workload_groups(&self) -> &[WorkloadGroup] {
        &self.groups
    }

    /// The clusters `workload` has a problem row on, as [`Self::workload_groups`] gives them, also
    /// when it is only one.
    pub fn workload_on(&self, workload: &ProblemWorkload) -> Vec<WorkloadOn> {
        workloads_on(&self.rows)
            .into_iter()
            .find(|group| group.workload == *workload)
            .map(|group| group.on)
            .unwrap_or_default()
    }

    /// Whether every cluster in scope was read in full, so an empty list means none.
    fn fully_checked(&self) -> bool {
        self.covered > 0 && self.not_covered.contexts.is_empty() && self.partial.contexts.is_empty()
    }

    pub fn with_home_coverage(mut self, coverage: crate::ui::home::FleetCoverage) -> Self {
        // Home also knows why a card is absent (still building, paused or waiting for sign-in).
        self.only_starting = coverage.starting == self.not_covered.contexts.len();
        self.home_coverage = Some(coverage);
        self
    }

    fn status(&self) -> String {
        let status = with_suppressed(&self.list_status(), self.suppressed);
        match self.home_coverage.as_ref().map_or(0, |c| c.not_watched) {
            0 => status,
            1 => format!("{status} 1 cluster in this set is not watched."),
            n => format!("{status} {n} clusters in this set are not watched."),
        }
    }

    /// What the list holds of the clusters it covers.
    fn list_status(&self) -> String {
        let shown = self.shown().len();
        if shown < self.entries.len() {
            showing(shown, self.entries.len())
        } else if !self.entries.is_empty() {
            format!(
                "{} problem {}.",
                self.entries.len(),
                if self.entries.len() == 1 {
                    "row"
                } else {
                    "rows"
                }
            )
        } else if self.fully_checked() {
            "No problems found.".to_owned()
        } else if self.covered > 0 {
            super::overview::NO_PROBLEMS_SO_FAR.to_owned()
        } else if let Some(coverage) = self.home_coverage.as_ref() {
            coverage.no_problem_data()
        } else {
            "Problem data is unavailable.".to_owned()
        }
    }

    /// The button that shows every row or only the top ones, when there are more than the top.
    fn view_all(&self, theme: &Theme) -> Option<impl IntoElement> {
        if !self.expandable || self.entries.len() <= MAX_PROBLEM_ROWS {
            return None;
        }
        let label = view_all_label(self.expanded, self.entries.len());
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
        let mut rows = Vec::new();
        let mut anchor_for = |row: &Row, handle: &Option<FocusHandle>| {
            let anchor = match row.severity {
                ProblemSeverity::Critical => critical.take(),
                ProblemSeverity::Warning => warning.take(),
            }
            .unwrap_or_else(|| ScrollAnchor::for_handle(scroll.clone()));
            reveal.extend(handle.clone().map(|handle| (handle, anchor.clone())));
            anchor
        };
        for entry in self.shown() {
            if let Some(header) = entry.header() {
                let first = &self.rows[header.members[0]];
                let anchor = anchor_for(first, &header.handle);
                rows.push(header.render(first, focus, theme, anchor));
            }
            for &index in entry.visible_members() {
                let row = &self.rows[index];
                let member = row.render(focus, theme, anchor_for(row, &row.handle));
                rows.push(if entry.header().is_some() {
                    div().pl_4().min_w_0().child(member).into_any_element()
                } else {
                    member.into_any_element()
                });
            }
        }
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
        let suppressed = (self.suppressed > 0).then(|| {
            let anchor = ScrollAnchor::for_handle(scroll.clone());
            reveal.extend(
                self.suppressed_handle
                    .clone()
                    .map(|handle| (handle, anchor.clone())),
            );
            h_flex()
                .id("cross-cluster-problems-suppressed-block")
                .when_some(self.suppressed_handle.as_ref(), |el, handle| {
                    el.track_focus(handle)
                })
                .anchor_scroll(Some(anchor))
                .child(show_button("cross-cluster-problems-suppressed"))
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
            .children(suppressed)
            .when_some(self.not_covered.text.clone(), |el, coverage| {
                el.child(note(
                    "cross-cluster-problem-coverage",
                    coverage,
                    if self.only_starting {
                        theme.muted_foreground
                    } else {
                        theme.warning
                    },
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

/// "Showing 20 of 25 problem rows."
pub(super) fn showing(shown: usize, total: usize) -> String {
    format!("Showing {shown} of {total} problem rows.")
}

/// The label of the button between the top [`MAX_PROBLEM_ROWS`] rows and all `total` of them.
pub(super) fn view_all_label(expanded: bool, total: usize) -> String {
    if expanded {
        format!("Show only the top {MAX_PROBLEM_ROWS}")
    } else {
        format!("View all {total} problem rows")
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
        self.id.clone()
    }
}

impl Row {
    /// What a click on the row opens.
    fn open_action(&self) -> OpenCrossClusterProblem {
        OpenCrossClusterProblem {
            object: self.open.clone(),
            feed: self.feed.clone(),
        }
    }

    fn render(&self, focus: &FocusHandle, theme: &Theme, anchor: ScrollAnchor) -> AnyElement {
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
            .tooltip(details.clone())
            .ghost()
            .max_w_full()
            .child(
                v_flex()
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
            .on_click(registry::on_click_in(focus.clone(), self.open_action()));
        self.with_actions(button, focus, Some(anchor))
            .into_any_element()
    }

    /// `button`, the row itself, with its menu button, Record, their keys and the note of where
    /// it was drawn.
    fn with_actions(
        &self,
        button: Button,
        focus: &FocusHandle,
        anchor: Option<ScrollAnchor>,
    ) -> Stateful<Div> {
        let id = self.id();
        let show_menu = ShowProblemRowMenu { row: id.clone() };
        let menu = Button::new(format!("{id}-menu"))
            .accessibility_label(format!("Actions for {} on {}", self.object, self.cluster))
            .xsmall()
            .ghost()
            .icon(IconName::Ellipsis)
            // Down and Up move between the rows, not onto their buttons; the row-menu key
            // opens this from the row.
            .tab_stop(false)
            .tooltip("Logs, Record, Investigate and Snooze (Shift-F10)")
            .on_click(registry::on_click_in(focus.clone(), show_menu.clone()));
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
        let target = focus.clone();
        let bounds = self.bounds.clone();
        h_flex()
            .id(format!("{id}-row"))
            .key_context(registry::PROBLEM_ROW)
            .on_action(move |_: &ShowRowMenu, window, cx| {
                if let Err(e) = registry::dispatch_in(&target, &show_menu, window, cx) {
                    registry::report_refusal(&e, cx);
                }
            })
            .when_some(record_action, |el, record| {
                let target = focus.clone();
                el.on_action(move |_: &RecordProblemRow, window, cx| {
                    if let Err(e) = registry::dispatch_in(&target, &record, window, cx) {
                        registry::report_refusal(&e, cx);
                    }
                })
            })
            .relative()
            .w_full()
            .min_w_0()
            .gap_1()
            .anchor_scroll(anchor)
            // Where the row is drawn, for its menu to open beside it from the keyboard.
            .child(
                canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            // Its actions sit right after its text, not at the far edge.
            .child(div().flex_initial().min_w_0().child(button))
            .child(menu)
            .children(record)
            .child(div().flex_1())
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
                .flat_map(|entry| {
                    let header = entry.header().map(|h| {
                        let row = &self.rows[h.members[0]];
                        CrossClusterProblemState {
                            id: h.id.clone(),
                            cluster: String::new(),
                            object: h.object.clone(),
                            severity: row.severity(),
                            summary: row.kind.summary(),
                            description: format!("{} {}", row.kind.summary(), h.coverage),
                            reason: None,
                            age: String::new(),
                            count: h.members.len(),
                            recordable: false,
                        }
                    });
                    header.into_iter().chain(
                        entry
                            .visible_members()
                            .iter()
                            .map(|&index| &self.rows[index])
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
                                description: row.description.clone(),
                                reason: row.reason,
                                age: row.age.clone(),
                                count: row.count,
                                recordable: row.record.is_some(),
                            }),
                    )
                })
                .collect(),
            total: self.entries.len(),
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
