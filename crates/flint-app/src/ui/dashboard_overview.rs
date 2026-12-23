//! The overview's detail: individual problems, capacity left per resource and node, and what the
//! cluster holds. Plain view models, built off the UI thread from one telemetry snapshot.
//!
//! Anything that could not be read says so. Usage without metrics-server is unavailable rather
//! than zero, and requests do not depend on it.

use std::cmp::Reverse;
use std::collections::HashSet;

use flint_core::metrics::{Share, Usage, share};
pub use flint_core::problem_list::MAX_PROBLEM_ROWS;
use flint_core::problem_list::{self, ClusterInput};
use flint_core::problems::{
    ExternalSecretsIssue, Problem, ProblemDetail, ProblemKind, ProblemSeverity, ProblemSubject,
    WorkloadKind, describe,
};
use flint_core::telemetry::{ClusterCapacity, Inventory, NodeCapacity, UsageRead, VersionCheck};
use flint_core::thresholds::ThresholdLevel;

use super::super::registry::{OpenObject, OpenView};
use super::cross_cluster::{age, problem_target, row_id};
use super::{NO_VALUE, cleaned, format_cpu, format_memory};

/// The most nodes in the allocation table.
pub const MAX_NODE_ROWS: usize = 50;
/// What a requested amount shows when it could not be read.
pub const UNKNOWN: &str = "unknown";
/// What usage shows when metrics do not cover it. Never zero.
pub const USAGE_UNAVAILABLE: &str = "unavailable";
/// What the problem list says before anything could be read.
pub const PROBLEMS_UNKNOWN: &str = "Individual problems cannot be checked yet.";
/// What the problem list says when every kind was read and nothing is wrong.
pub const NO_PROBLEMS: &str = "No problems found.";
/// What the problem list says when nothing is wrong in the kinds that could be read.
pub const NO_PROBLEMS_SO_FAR: &str = "No problems in what could be checked.";
/// What the capacity section says while nodes cannot be read.
pub const CAPACITY_UNKNOWN: &str = "Capacity cannot be checked yet.";

/// The active cluster a row was built for, so that a click from an old frame cannot open an
/// object on another cluster or API server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenScope {
    pub cluster: String,
    pub server: Option<String>,
}

/// The ranked list of individual problems.
#[derive(Clone, Debug, PartialEq)]
pub enum ProblemsPanel {
    /// Nothing could be read.
    Unknown,
    Rows {
        /// Every row, most severe first. The view shows the top [`MAX_PROBLEM_ROWS`] until asked
        /// for all.
        rows: Vec<ProblemRow>,
        /// Problems left out because they may still settle by themselves.
        settling: usize,
        /// Problems left out because a suppression hides them.
        suppressed: usize,
        /// Some problem kinds could not be read.
        incomplete: bool,
    },
}

/// The problems of one kind under one controller, or on one object, and what the row opens.
#[derive(Clone, Debug, PartialEq)]
pub struct ProblemRow {
    pub severity: ProblemSeverity,
    pub summary: &'static str,
    /// The limit or condition message the summary is shown with.
    pub detail: Option<ProblemDetail>,
    /// `Pod shop/web-0 (app)`, or `Deployment shop/web` for several of its pods.
    pub object: String,
    pub open: OpenObject,
    /// ExternalSecrets behind an External Secrets problem.
    pub affected: usize,
    /// How many problems the row stands for.
    pub problems: usize,
    /// The row's element id, as [`row_id`] gives it.
    pub id: String,
    /// How long ago its newest problem started, when the object says.
    pub since: Option<String>,
}

impl ProblemRow {
    /// The row in one line, for accessibility and tests.
    pub fn label(&self) -> String {
        let severity = match self.severity {
            ProblemSeverity::Critical => "Critical",
            ProblemSeverity::Warning => "Warning",
        };
        match &self.since {
            // The object stays last: it is what a row is found by.
            Some(since) => format!(
                "{severity}: {}, {since}, on {}",
                self.description(),
                self.object
            ),
            None => format!("{severity}: {} on {}", self.description(), self.object),
        }
    }

    /// The summary with its detail, cleaned for display, and the count of affected objects or of
    /// the problems grouped.
    pub fn description(&self) -> std::borrow::Cow<'static, str> {
        let described = described(self.summary, self.detail.as_ref(), self.affected);
        if self.affected == 0 && self.problems > 1 {
            format!("{described} ({} problems)", self.problems).into()
        } else {
            described
        }
    }
}

/// A problem's summary with its detail, cleaned for display, and the count of the objects it
/// affects: what the overview's rows and a list's say of it.
pub(in crate::ui) fn described(
    summary: &'static str,
    detail: Option<&ProblemDetail>,
    affected: usize,
) -> std::borrow::Cow<'static, str> {
    let described = match describe(summary, detail) {
        std::borrow::Cow::Owned(text) => cleaned(&text).into(),
        summary => summary,
    };
    if affected > 0 {
        format!("{described} ({affected} affected)").into()
    } else {
        described
    }
}

/// The kind as `OpenObject` takes it, the kind as shown, and the object's place.
pub(super) fn subject_parts(subject: &ProblemSubject) -> (&'static str, &'static str, &str, &str) {
    match subject {
        ProblemSubject::Container { namespace, pod, .. } => ("pods", "Pod", namespace, pod),
        ProblemSubject::Pod {
            namespace, name, ..
        } => ("pods", "Pod", namespace, name),
        ProblemSubject::Node { name, .. } => ("nodes", "Node", "", name),
        ProblemSubject::Job {
            namespace, name, ..
        } => ("jobs", "Job", namespace, name),
        ProblemSubject::Workload {
            kind,
            namespace,
            name,
            ..
        } => {
            let (open, shown) = match kind {
                WorkloadKind::Deployment => ("deployments", "Deployment"),
                WorkloadKind::StatefulSet => ("statefulsets", "StatefulSet"),
                WorkloadKind::DaemonSet => ("daemonsets", "DaemonSet"),
            };
            (open, shown, namespace, name)
        }
        ProblemSubject::Scaler {
            scaler,
            namespace,
            name,
            ..
        } => (scaler.qualified_plural(), scaler.kind(), namespace, name),
        ProblemSubject::ExternalSecrets(subject) => (
            subject.kind.qualified_plural(),
            subject.kind.kind(),
            subject.namespace.as_deref().unwrap_or_default(),
            &subject.name,
        ),
        ProblemSubject::GitOps {
            kind,
            namespace,
            name,
            ..
        } => (kind.qualified_plural(), kind.kind(), namespace, name),
        ProblemSubject::HelmRelease { namespace, name } => {
            (HELM_RELEASES_KIND, "Helm release", namespace, name)
        }
    }
}

/// The kind an `OpenObject` names to open a cluster's Helm releases, which are not a resource
/// list: it opens the Helm releases tab.
pub(in crate::ui) const HELM_RELEASES_KIND: &str = "helm.sh/releases";

pub(super) fn object_label(shown: &str, namespace: &str, name: &str) -> String {
    let place = if namespace.is_empty() {
        cleaned(name)
    } else {
        format!("{}/{}", cleaned(namespace), cleaned(name))
    };
    format!("{} {place}", cleaned(shown))
}

pub(in crate::ui) fn subject_label(subject: &ProblemSubject) -> String {
    let (_, shown, namespace, name) = subject_parts(subject);
    let object = object_label(shown, namespace, name);
    match subject {
        ProblemSubject::Container { container, .. } => format!("{object} ({})", cleaned(container)),
        _ => object,
    }
}

impl OpenScope {
    pub(super) fn object(&self, kind: String, namespace: &str, name: &str) -> OpenObject {
        OpenObject {
            kind,
            namespace: (!namespace.is_empty()).then(|| namespace.to_owned()),
            name: name.to_owned(),
            cluster: Some(self.cluster.clone()),
            server: self.server.clone(),
        }
    }
}

/// The problems to list: one row per controller and kind of problem, or per object with no known
/// controller, as Home groups them. Most severe first, then newest, then by name. `problems` are
/// those the tiles count ([`TelemetrySnapshot::counted_problems`]); the `settling` ones still in
/// their hold-down and the `suppressed` ones are only counted apart.
///
/// [`TelemetrySnapshot::counted_problems`]: flint_core::telemetry::TelemetrySnapshot::counted_problems
pub fn problems_panel(
    problems: &[Problem],
    settling: usize,
    suppressed: usize,
    readable: bool,
    incomplete: bool,
    scope: &OpenScope,
    now: jiff::Timestamp,
) -> ProblemsPanel {
    if !readable {
        return ProblemsPanel::Unknown;
    }
    let cluster = &scope.cluster;
    let input = ClusterInput::Covered { cluster, problems };
    // A row of several problems is as old as its oldest only if every one says when it began.
    let undated: HashSet<ProblemKind> = problems
        .iter()
        .filter(|problem| problem.since.is_none())
        .map(Problem::kind)
        .collect();
    ProblemsPanel::Rows {
        rows: problem_list::build_capped([input], now, usize::MAX)
            .rows
            .into_iter()
            .map(|row| {
                let (object, open) = problem_target(&row, scope.server.clone());
                let external_secrets = matches!(row.kind, ProblemKind::ExternalSecrets(..));
                ProblemRow {
                    id: row_id(&row, &open),
                    since: since_words(&row, &undated),
                    severity: row.severity,
                    summary: row.summary,
                    detail: row.detail,
                    object,
                    open,
                    affected: if external_secrets { row.count } else { 0 },
                    problems: if external_secrets { 1 } else { row.count },
                }
            })
            .collect(),
        settling,
        suppressed,
        incomplete,
    }
}

/// How long ago `row` started, in Home's form, where that is known: a crash loop or OOM kill's
/// latest exit, a stale resource's last sync, and the start the object of a pod, node, Job or
/// workload records. An autoscaler's and a GitOps object's start can be when Flint first saw it,
/// so none is given; nor for a row of several of a kind of which one has no start.
fn since_words(row: &problem_list::ProblemRow, undated: &HashSet<ProblemKind>) -> Option<String> {
    if row.count > 1 && undated.contains(&row.kind) {
        return None;
    }
    let age = age(row.age?);
    // "now ago" is no time at all.
    let ago = if age == "now" {
        "just now".to_owned()
    } else {
        format!("{age} ago")
    };
    match row.kind {
        ProblemKind::CrashLoop | ProblemKind::OomKilled => Some(format!("last exit {ago}")),
        ProblemKind::ExternalSecrets(_, ExternalSecretsIssue::Stale) => {
            Some(format!("last synced {ago}"))
        }
        ProblemKind::PodPending
        | ProblemKind::NodeNotReady
        | ProblemKind::JobFailed
        | ProblemKind::WorkloadShort => Some(match (row.count > 1, age == "now") {
            (_, true) => "just started".to_owned(),
            (true, false) => format!("newest {age}"),
            (false, false) => age,
        }),
        _ => None,
    }
}

/// "2 suppressed.": what a view says beside counts that leave suppressed problems out.
pub(in crate::ui) fn suppressed_note(suppressed: usize) -> String {
    format!("{suppressed} suppressed.")
}

/// `text`, a sentence about the problems found, with how many more are suppressed: "No problems
/// found (2 suppressed).", so it never reads as an all-clear.
pub(in crate::ui) fn with_suppressed(text: &str, suppressed: usize) -> String {
    match suppressed {
        0 => text.to_owned(),
        n => format!("{} ({n} suppressed).", text.trim_end_matches('.')),
    }
}

/// How much of one resource is left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapacityCard {
    pub label: &'static str,
    pub left: String,
    pub allocatable: String,
    pub requested: String,
    /// How much of the bar is requested.
    pub requested_percent: Option<u32>,
    /// What `left` counts: what no pod requests, or what is free.
    pub word: &'static str,
    /// Where the bar marks live usage, only when every node reported it.
    pub used_percent: Option<u32>,
    /// `used_percent` against the cluster's threshold.
    pub used_level: ThresholdLevel,
    /// `None` for a resource with no live usage, such as pod slots.
    pub used: Option<String>,
    /// `None` for a resource with no limits, such as pod slots.
    pub limits: Option<String>,
}

impl CapacityCard {
    /// The card in one line, for accessibility and tests.
    pub fn description(&self) -> String {
        let mut text = format!(
            "{}: {} {} of {}, requested {}",
            self.label, self.left, self.word, self.allocatable, self.requested
        );
        if let Some(used) = &self.used {
            text.push_str(&format!(", used {used}"));
        }
        if let Some(limits) = &self.limits {
            text.push_str(&format!(", limits {limits}"));
        }
        text
    }
}

/// One row of the allocation table.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeRow {
    pub name: String,
    /// The node's own name, which `name` is cleaned from.
    pub node: String,
    /// "CPU limits 2 cores (50%), memory limits 1 GiB (25%)".
    pub limits: String,
    /// What a click opens, once the panel is bound to its cluster.
    pub open: Option<OpenObject>,
    pub cpu_requested: String,
    pub memory_requested: String,
    pub pods: String,
    pub cpu_used: String,
    pub memory_used: String,
}

impl NodeRow {
    /// The row in one line, for accessibility and tests.
    pub fn label(&self) -> String {
        format!(
            "{}: CPU requested {}, memory requested {}, pods {}, CPU used {}, memory used {}, {}",
            self.name,
            self.cpu_requested,
            self.memory_requested,
            self.pods,
            self.cpu_used,
            self.memory_used,
            self.limits
        )
    }
}

/// The capacity section.
#[derive(Clone, Debug, PartialEq)]
pub enum CapacityPanel {
    /// Nodes could not be read.
    Unknown,
    Known {
        cards: Box<[CapacityCard; 3]>,
        /// Most allocated first, at most [`MAX_NODE_ROWS`], out of `total_nodes`.
        rows: Vec<NodeRow>,
        total_nodes: usize,
        /// Why the cluster's usage is unavailable though some nodes report it.
        usage_note: Option<String>,
    },
}

fn percent(part: u64, whole: Option<u64>) -> Option<u32> {
    match share(part, whole) {
        Share::Percent(percent) => Some(percent),
        Share::NotSet | Share::ZeroBudget => None,
    }
}

fn amount(value: Option<u64>, whole: Option<u64>, format: fn(u64) -> String) -> String {
    match value {
        None => UNKNOWN.to_owned(),
        Some(value) => match percent(value, whole) {
            Some(percent) => format!("{} ({percent}%)", format(value)),
            None => format(value),
        },
    }
}

fn used(value: Option<u64>, whole: Option<u64>, format: fn(u64) -> String) -> String {
    value.map_or_else(
        || USAGE_UNAVAILABLE.to_owned(),
        |value| amount(Some(value), whole, format),
    )
}

fn count(value: u64) -> String {
    value.to_string()
}

fn card(
    label: &'static str,
    allocatable: Option<u64>,
    requested: Option<u64>,
    format: fn(u64) -> String,
) -> CapacityCard {
    let left = allocatable
        .zip(requested)
        .map(|(whole, part)| whole.saturating_sub(part));
    CapacityCard {
        label,
        left: left.map_or_else(|| UNKNOWN.to_owned(), format),
        allocatable: allocatable.map_or_else(|| UNKNOWN.to_owned(), format),
        requested: amount(requested, allocatable, format),
        requested_percent: requested.and_then(|part| percent(part, allocatable)),
        word: "unrequested",
        used_percent: None,
        used_level: ThresholdLevel::Unknown,
        used: None,
        limits: None,
    }
}

/// The highest share of a node that is requested, to rank it. `None` if no share is known.
fn allocated_rank(node: &NodeCapacity) -> Option<u32> {
    let cpu = node.requests.cpu.and_then(|part| {
        percent(
            part.nanos(),
            node.allocatable.cpu.map(|whole| whole.nanos()),
        )
    });
    let memory = node.requests.memory.and_then(|part| {
        percent(
            part.bytes(),
            node.allocatable.memory.map(|whole| whole.bytes()),
        )
    });
    let pods = node
        .pods
        .and_then(|part| percent(part, node.allocatable.pods));
    [cpu, memory, pods].into_iter().flatten().max()
}

fn node_row(node: &NodeCapacity, usage: Option<Usage>) -> NodeRow {
    let cpu_whole = node.allocatable.cpu.map(|cpu| cpu.nanos());
    let memory_whole = node.allocatable.memory.map(|memory| memory.bytes());
    let part = |value: Option<u64>| value.map_or_else(|| UNKNOWN.to_owned(), count);
    NodeRow {
        name: cleaned(&node.name),
        node: node.name.clone(),
        limits: format!(
            "CPU limits {}, memory limits {}",
            amount(node.limits.cpu.map(|c| c.nanos()), cpu_whole, format_cpu),
            amount(
                node.limits.memory.map(|m| m.bytes()),
                memory_whole,
                format_memory
            )
        ),
        open: None,
        cpu_requested: amount(node.requests.cpu.map(|c| c.nanos()), cpu_whole, format_cpu),
        memory_requested: amount(
            node.requests.memory.map(|m| m.bytes()),
            memory_whole,
            format_memory,
        ),
        pods: format!("{} / {}", part(node.pods), part(node.allocatable.pods)),
        cpu_used: used(usage.map(|u| u.cpu.nanos()), cpu_whole, format_cpu),
        memory_used: used(usage.map(|u| u.memory.bytes()), memory_whole, format_memory),
    }
}

/// The capacity of `capacity`, with live usage where `usage` covers every node counted.
pub fn capacity_panel(
    capacity: Option<&ClusterCapacity>,
    usage: &UsageRead<String>,
) -> CapacityPanel {
    let Some(capacity) = capacity else {
        return CapacityPanel::Unknown;
    };
    let nodes = &capacity.nodes;
    let per_node: Vec<Option<Usage>> = nodes.iter().map(|n| usage.get(&n.name)).collect();
    let missing = per_node.iter().filter(|u| u.is_none()).count();
    let total_usage = (missing == 0 && !nodes.is_empty()).then(|| {
        per_node.iter().flatten().fold((0u64, 0u64), |(c, m), u| {
            (
                c.saturating_add(u.cpu.nanos()),
                m.saturating_add(u.memory.bytes()),
            )
        })
    });
    let usage_note = (matches!(usage, UsageRead::Current(_)) && missing > 0).then(|| {
        format!(
            "Usage is missing for {missing} of {} nodes, so the cluster total is unavailable.",
            nodes.len()
        )
    });

    let (allocatable, requests, limits) = (
        capacity.allocatable(),
        capacity.requests(),
        capacity.limits(),
    );
    let cpu_whole = allocatable.cpu.map(|cpu| cpu.nanos());
    let memory_whole = allocatable.memory.map(|memory| memory.bytes());
    let cpu = CapacityCard {
        used: Some(used(total_usage.map(|t| t.0), cpu_whole, format_cpu)),
        used_percent: total_usage.and_then(|t| percent(t.0, cpu_whole)),
        limits: Some(amount(limits.cpu.map(|c| c.nanos()), cpu_whole, format_cpu)),
        ..card(
            "CPU",
            cpu_whole,
            requests.cpu.map(|c| c.nanos()),
            format_cpu,
        )
    };
    let memory = CapacityCard {
        used: Some(used(total_usage.map(|t| t.1), memory_whole, format_memory)),
        used_percent: total_usage.and_then(|t| percent(t.1, memory_whole)),
        limits: Some(amount(
            limits.memory.map(|m| m.bytes()),
            memory_whole,
            format_memory,
        )),
        ..card(
            "Memory",
            memory_whole,
            requests.memory.map(|m| m.bytes()),
            format_memory,
        )
    };
    let pods = CapacityCard {
        word: "left",
        ..card("Pod slots", allocatable.pods, capacity.pods(), count)
    };

    let mut order: Vec<usize> = (0..nodes.len()).collect();
    order.sort_by_cached_key(|&at| (Reverse(allocated_rank(&nodes[at])), nodes[at].name.clone()));
    let rows = order
        .into_iter()
        .take(MAX_NODE_ROWS)
        .map(|at| node_row(&nodes[at], per_node[at]))
        .collect();
    CapacityPanel::Known {
        cards: Box::new([cpu, memory, pods]),
        rows,
        total_nodes: nodes.len(),
        usage_note,
    }
}

/// One clickable count of what the cluster holds.
#[derive(Clone, Debug, PartialEq)]
pub struct InventoryCount {
    pub label: &'static str,
    /// `None` when its kind could not be read: it then opens nothing.
    pub count: Option<usize>,
    pub open: OpenView,
}

impl InventoryCount {
    /// The number as shown.
    pub fn value(&self) -> String {
        self.count
            .map_or_else(|| NO_VALUE.to_owned(), |count| count.to_string())
    }

    /// The count in one line, for accessibility and tests.
    pub fn description(&self) -> String {
        match self.count {
            Some(count) => format!("{}: {count}", self.label),
            None => format!("{}: {UNKNOWN}", self.label),
        }
    }
}

/// What is in the cluster.
#[derive(Clone, Debug, PartialEq)]
pub struct InventoryPanel {
    pub version: String,
    pub counts: Vec<InventoryCount>,
}

/// The inventory of one snapshot.
pub fn inventory_panel(
    inventory: &Inventory,
    version: &VersionCheck,
    scope: &OpenScope,
) -> InventoryPanel {
    let entry = |label, kind: &str, count| InventoryCount {
        label,
        count,
        open: OpenView {
            kind: kind.to_owned(),
            cluster: Some(scope.cluster.clone()),
            server: scope.server.clone(),
            ..Default::default()
        },
    };
    InventoryPanel {
        version: match version {
            VersionCheck::Waiting => "Checking…".to_owned(),
            VersionCheck::Known(version) => cleaned(version),
            VersionCheck::Unknown => "Unknown".to_owned(),
        },
        counts: vec![
            entry("Nodes", "nodes", inventory.nodes),
            entry("Pods", "pods", inventory.pods),
            entry("Deployments", "deployments", inventory.deployments),
            entry("StatefulSets", "statefulsets", inventory.stateful_sets),
            entry("DaemonSets", "daemonsets", inventory.daemon_sets),
            entry("Jobs", "jobs", inventory.jobs),
        ],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use flint_core::metrics::{Cpu, Memory, MetricsError};
    use flint_core::problems::ProblemKind;
    use flint_core::telemetry::{Allocatable, Reserved};
    use jiff::Timestamp;

    use super::*;
    use flint_core::problems::ProblemId;

    const CORE: u64 = 1_000_000_000;
    const GIB: u64 = 1 << 30;

    fn scope() -> OpenScope {
        OpenScope {
            cluster: "one".into(),
            server: Some("https://one".into()),
        }
    }

    fn problem(kind: ProblemKind, subject: ProblemSubject, since: Option<i64>) -> Problem {
        Problem {
            id: ProblemId {
                cluster: Arc::from("one"),
                kind,
                subject,
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: None,
            since: since.map(|s| Timestamp::from_second(s).unwrap()),
            detail: None,
        }
    }

    fn job(name: &str, since: i64) -> Problem {
        problem(
            ProblemKind::JobFailed,
            ProblemSubject::Job {
                namespace: "shop".into(),
                name: name.into(),
                uid: None,
            },
            Some(since),
        )
    }

    fn node_problem(name: &str) -> Problem {
        problem(
            ProblemKind::NodeNotReady,
            ProblemSubject::Node {
                name: name.into(),
                uid: None,
            },
            Some(1),
        )
    }

    fn rows(panel: &ProblemsPanel) -> &[ProblemRow] {
        match panel {
            ProblemsPanel::Rows { rows, .. } => rows,
            ProblemsPanel::Unknown => panic!("unknown"),
        }
    }

    #[test]
    fn a_node_pool_problem_opens_karpenter_when_two_groups_serve_node_pools() {
        use crate::ui::support_tests::{discovery, entry, section};
        use flint_core::problems::{Scaler, ScalingIssue};
        use flint_core::{KindId, SectionKind};

        let groups = ["other.example.com", "karpenter.sh"];
        let discovery = discovery(
            groups
                .into_iter()
                .map(|group| {
                    section(
                        group,
                        SectionKind::ApiGroup,
                        vec![entry(group, "nodepools", "NodePool", "NodePools", false)],
                    )
                })
                .collect(),
        );
        assert!(discovery.nav_entry("nodepools").is_err());
        let pool = problem(
            ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::CannotScale),
            ProblemSubject::Scaler {
                scaler: Scaler::NodePool,
                namespace: String::new(),
                name: "general".into(),
                uid: None,
            },
            Some(1),
        );
        let panel = problems_panel(&[pool], 0, 0, true, false, &scope(), Timestamp::UNIX_EPOCH);
        let open = rows(&panel)[0].open.clone();
        assert_eq!(
            discovery.nav_entry(&open.kind).unwrap().id,
            KindId::new("karpenter.sh", "nodepools")
        );
        assert_eq!(open.name, "general");
        assert_eq!(open.namespace, None);
    }

    #[test]
    fn a_problem_row_says_its_limit_or_condition_message() {
        use flint_core::SafeErrorText;
        use flint_core::problems::{ResourceLimit, Scaler, ScalingIssue};

        let pool = |issue| {
            problem(
                ProblemKind::Scaling(Scaler::NodePool, issue),
                ProblemSubject::Scaler {
                    scaler: Scaler::NodePool,
                    namespace: String::new(),
                    name: "general".into(),
                    uid: None,
                },
                Some(1),
            )
        };
        let mut limited = pool(ScalingIssue::AtMaximum);
        limited.detail = Some(ProblemDetail::Limit(ResourceLimit {
            resource: "cpu".into(),
            used: "96".into(),
            limit: "96".into(),
        }));
        let mut broken = pool(ScalingIssue::CannotScale);
        broken.detail = Some(ProblemDetail::Message(SafeErrorText::server(
            "quota\u{202e} exceeded",
        )));
        let panel = problems_panel(
            &[limited, broken],
            0,
            0,
            true,
            false,
            &scope(),
            Timestamp::UNIX_EPOCH,
        );
        let descriptions: Vec<String> = rows(&panel)
            .iter()
            .map(|row| row.description().into_owned())
            .collect();
        assert!(
            descriptions.contains(
                &"NodePool has been at one of its resource limits for longer than its threshold \u{2014} now at its cpu limit (96 of 96)"
                    .to_owned()
            ),
            "{descriptions:?}"
        );
        // Text from the server is cleaned of invisible characters before it is drawn.
        assert!(
            descriptions.contains(&"NodePool is not ready: quota  exceeded".to_owned()),
            "{descriptions:?}"
        );
    }

    #[test]
    fn problems_rank_by_severity_then_newest_and_open_their_exact_object() {
        let problems = [job("old", 10), job("new", 20), node_problem("node-1")];
        let panel = problems_panel(
            &problems,
            0,
            0,
            true,
            false,
            &scope(),
            Timestamp::UNIX_EPOCH,
        );
        let rows = rows(&panel);
        assert_eq!(rows[0].object, "Node node-1");
        assert_eq!(rows[1].object, "Job shop/new");
        assert_eq!(rows[2].object, "Job shop/old");
        assert_eq!(
            rows[1].open,
            OpenObject {
                kind: "jobs".into(),
                namespace: Some("shop".into()),
                name: "new".into(),
                cluster: Some("one".into()),
                server: Some("https://one".into()),
            }
        );
        assert_eq!(rows[0].open.namespace, None);
    }

    #[test]
    fn a_container_problem_opens_its_pod_and_names_the_container() {
        let crash = problem(
            ProblemKind::CrashLoop,
            ProblemSubject::Container {
                namespace: "shop".into(),
                pod: "web-0".into(),
                pod_uid: None,
                container: "app".into(),
            },
            None,
        );
        let panel = problems_panel(&[crash], 0, 0, true, false, &scope(), Timestamp::UNIX_EPOCH);
        let row = &rows(&panel)[0];
        assert_eq!(row.object, "Pod shop/web-0 (app)");
        assert_eq!(row.open.kind, "pods");
        assert_eq!(row.open.name, "web-0");
    }

    #[test]
    fn a_problem_still_settling_is_counted_apart_and_not_listed() {
        let problems = [job("b", 2)];
        let panel = problems_panel(
            &problems,
            1,
            0,
            true,
            false,
            &scope(),
            Timestamp::UNIX_EPOCH,
        );
        let ProblemsPanel::Rows { rows, settling, .. } = panel else {
            panic!("unknown");
        };
        assert_eq!((rows.len(), settling), (1, 1));
        assert_eq!(rows[0].open.name, "b");
    }

    #[test]
    fn an_unreadable_cluster_has_no_problem_list_rather_than_an_empty_one() {
        assert_eq!(
            problems_panel(&[], 0, 0, false, true, &scope(), Timestamp::UNIX_EPOCH),
            ProblemsPanel::Unknown
        );
    }

    fn node(name: &str, cpu: u64, requested_cores: u64, pods: u64) -> NodeCapacity {
        NodeCapacity {
            name: name.into(),
            allocatable: Allocatable {
                cpu: Some(Cpu::from_nanos(cpu * CORE)),
                memory: Some(Memory::from_bytes(8 * GIB)),
                pods: Some(100),
            },
            requests: Reserved {
                cpu: Some(Cpu::from_nanos(requested_cores * CORE)),
                memory: Some(Memory::from_bytes(GIB)),
            },
            limits: Reserved {
                cpu: Some(Cpu::from_nanos(requested_cores * CORE)),
                memory: Some(Memory::from_bytes(GIB)),
            },
            pods: Some(pods),
        }
    }

    fn capacity(nodes: Vec<NodeCapacity>) -> ClusterCapacity {
        ClusterCapacity {
            nodes: nodes.into(),
        }
    }

    fn usage(entries: &[(&str, u64)]) -> UsageRead<String> {
        let map: BTreeMap<String, Usage> = entries
            .iter()
            .map(|(name, cores)| {
                (
                    (*name).to_owned(),
                    Usage {
                        cpu: Cpu::from_nanos(cores * CORE),
                        memory: Memory::from_bytes(GIB),
                    },
                )
            })
            .collect();
        UsageRead::Current(Arc::new(map))
    }

    fn known(panel: CapacityPanel) -> ([CapacityCard; 3], Vec<NodeRow>, usize, Option<String>) {
        match panel {
            CapacityPanel::Known {
                cards,
                rows,
                total_nodes,
                usage_note,
            } => (*cards, rows, total_nodes, usage_note),
            CapacityPanel::Unknown => panic!("unknown"),
        }
    }

    #[test]
    fn requests_render_without_metrics_server_and_usage_is_unavailable_not_zero() {
        let capacity = capacity(vec![node("a", 4, 1, 10)]);
        let read = UsageRead::Unavailable(MetricsError::NotInstalled);
        let (cards, rows, _, note) = known(capacity_panel(Some(&capacity), &read));
        assert_eq!(cards[0].left, "3.00 cores");
        assert_eq!(cards[0].requested, "1.00 cores (25%)");
        assert_eq!(cards[0].used.as_deref(), Some(USAGE_UNAVAILABLE));
        assert_eq!(cards[1].used.as_deref(), Some(USAGE_UNAVAILABLE));
        assert_eq!(rows[0].cpu_requested, "1.00 cores (25%)");
        assert_eq!(rows[0].cpu_used, USAGE_UNAVAILABLE);
        assert_eq!(rows[0].memory_used, USAGE_UNAVAILABLE);
        assert_eq!(note, None, "the install hint covers a missing metrics API");
    }

    #[test]
    fn a_node_without_metrics_makes_the_total_unavailable_and_keeps_the_others() {
        let capacity = capacity(vec![node("a", 4, 1, 1), node("b", 4, 1, 1)]);
        let (cards, rows, _, note) = known(capacity_panel(Some(&capacity), &usage(&[("a", 2)])));
        assert_eq!(cards[0].used.as_deref(), Some(USAGE_UNAVAILABLE));
        assert_eq!(rows[0].cpu_used, "2.00 cores (50%)");
        assert_eq!(rows[1].cpu_used, USAGE_UNAVAILABLE);
        assert!(note.unwrap().contains("1 of 2"));
    }

    #[test]
    fn usage_totals_every_node_when_all_report() {
        let capacity = capacity(vec![node("a", 4, 1, 1), node("b", 4, 1, 1)]);
        let read = usage(&[("a", 1), ("b", 3)]);
        let (cards, ..) = known(capacity_panel(Some(&capacity), &read));
        assert_eq!(cards[0].used.as_deref(), Some("4.00 cores (50%)"));
    }

    #[test]
    fn nodes_sort_by_their_most_allocated_resource_with_unknown_last() {
        let mut unknown = node("a-unknown", 4, 0, 0);
        unknown.requests = Reserved::default();
        unknown.pods = None;
        let capacity = capacity(vec![
            unknown,
            node("b-low", 4, 1, 1),
            node("c-high", 4, 3, 1),
            node("d-pods", 4, 1, 90),
        ]);
        let (_, rows, ..) = known(capacity_panel(Some(&capacity), &UsageRead::Waiting));
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["d-pods", "c-high", "b-low", "a-unknown"]);
        assert_eq!(rows[3].cpu_requested, UNKNOWN);
        assert_eq!(rows[3].pods, "unknown / 100");
    }

    #[test]
    fn unknown_requests_leave_what_is_left_unknown() {
        let mut one = node("a", 4, 1, 1);
        one.requests.cpu = None;
        let capacity = capacity(vec![one]);
        let (cards, ..) = known(capacity_panel(Some(&capacity), &UsageRead::Waiting));
        assert_eq!(cards[0].left, UNKNOWN);
        assert_eq!(cards[0].requested, UNKNOWN);
        assert_eq!(cards[0].requested_percent, None);
        assert_eq!(cards[0].allocatable, "4.00 cores");
    }

    #[test]
    fn the_table_is_bounded_and_keeps_the_node_count() {
        let nodes = (0..MAX_NODE_ROWS + 3)
            .map(|i| node(&format!("n-{i}"), 4, 1, 1))
            .collect();
        let capacity = capacity(nodes);
        let (_, rows, total, _) = known(capacity_panel(Some(&capacity), &UsageRead::Waiting));
        assert_eq!(rows.len(), MAX_NODE_ROWS);
        assert_eq!(total, MAX_NODE_ROWS + 3);
    }

    #[test]
    fn no_readable_nodes_is_unknown_capacity() {
        assert_eq!(
            capacity_panel(None, &UsageRead::Waiting),
            CapacityPanel::Unknown
        );
    }

    #[test]
    fn inventory_counts_open_their_kind_here_and_unknown_is_not_zero() {
        let inventory = Inventory {
            nodes: Some(3),
            pods: None,
            ..Inventory::default()
        };
        let panel = inventory_panel(&inventory, &VersionCheck::Known("v1.31.2".into()), &scope());
        assert_eq!(panel.version, "v1.31.2");
        assert_eq!(panel.counts[0].description(), "Nodes: 3");
        assert_eq!(panel.counts[0].open.kind, "nodes");
        assert_eq!(panel.counts[0].open.cluster.as_deref(), Some("one"));
        assert_eq!(panel.counts[1].value(), NO_VALUE);
        assert_eq!(panel.counts[1].description(), "Pods: unknown");
    }

    #[test]
    fn a_version_that_failed_reads_as_unknown() {
        let panel = inventory_panel(&Inventory::default(), &VersionCheck::Unknown, &scope());
        assert_eq!(panel.version, "Unknown");
    }
}

#[cfg(test)]
#[path = "dashboard_overview_tests.rs"]
mod problem_tests;
