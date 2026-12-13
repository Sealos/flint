//! The ownership tree of one namespace, for the resource diagram.
//!
//! Built from store snapshots alone: Deployment to ReplicaSet to Pods, StatefulSet and DaemonSet
//! to Pods, and CronJob to Job to Pods. A row's parent is the object named by its controller
//! owner reference ([`Row::controller_owner`]), looked up by uid among the rows of the same
//! namespace and of the kind the reference names. Anything else (no owner, an owner in another
//! namespace, an owner of a kind the diagram does not draw or could not list) stands on its own.
//!
//! The tree stays small enough to draw: empty ReplicaSets and finished Jobs start collapsed, a
//! group of more than [`POD_GROUP_LIMIT`] pods carries a count instead of its pods, and past
//! [`NODE_LIMIT`] nodes the rest becomes one summary node. Status comes
//! from the list code's own health rules ([`ReplicaFacts::health`] and [`status_health`]).
//!
//! [`build`] makes no API requests: it is a pure function over snapshots.

// module-tests: diagram_tests.rs

use std::collections::HashMap;
use std::sync::Arc;

use crate::problems::{StatusHealth, ready_count, status_health};
use crate::replicas::{Health, ReplicaFacts};
use crate::store::{KindSnapshot, RefusalCause, SyncState};
use crate::table::{Cell, ColumnRole, Row};

/// A group with more pods than this carries a count instead of every pod.
pub const POD_GROUP_LIMIT: usize = 50;

/// About the most nodes a diagram holds. Past it, the remaining top-level trees become one
/// summary ([`Diagram::more`]); whole trees are kept or summarized. The first tree is always
/// kept, and inside it the children that no longer fit become one [`Node::More`].
pub const NODE_LIMIT: usize = 500;

/// The kinds the diagram draws, in the order top-level objects are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DiagramKind {
    Deployment,
    StatefulSet,
    DaemonSet,
    CronJob,
    ReplicaSet,
    Job,
    Pod,
}

impl DiagramKind {
    pub const ALL: [DiagramKind; 7] = [
        DiagramKind::Deployment,
        DiagramKind::StatefulSet,
        DiagramKind::DaemonSet,
        DiagramKind::CronJob,
        DiagramKind::ReplicaSet,
        DiagramKind::Job,
        DiagramKind::Pod,
    ];

    /// The kind of a snapshot, from its `plural.group` id.
    pub fn of_kind_id(id: &str) -> Option<Self> {
        Some(match id {
            "deployments.apps" => DiagramKind::Deployment,
            "statefulsets.apps" => DiagramKind::StatefulSet,
            "daemonsets.apps" => DiagramKind::DaemonSet,
            "cronjobs.batch" => DiagramKind::CronJob,
            "replicasets.apps" => DiagramKind::ReplicaSet,
            "jobs.batch" => DiagramKind::Job,
            "pods" => DiagramKind::Pod,
            _ => return None,
        })
    }

    /// The kind an owner reference names, by its API group and kind.
    fn of_owner(group: &str, kind: &str) -> Option<Self> {
        Some(match (group, kind) {
            ("apps", "Deployment") => DiagramKind::Deployment,
            ("apps", "StatefulSet") => DiagramKind::StatefulSet,
            ("apps", "DaemonSet") => DiagramKind::DaemonSet,
            ("batch", "CronJob") => DiagramKind::CronJob,
            ("apps", "ReplicaSet") => DiagramKind::ReplicaSet,
            ("batch", "Job") => DiagramKind::Job,
            ("", "Pod") => DiagramKind::Pod,
            _ => return None,
        })
    }

    /// Whether an object of this kind is drawn inside one of `owner`.
    fn can_be_owned_by(self, owner: DiagramKind) -> bool {
        use DiagramKind::*;
        matches!(
            (owner, self),
            (Deployment, ReplicaSet)
                | (CronJob, Job)
                | (ReplicaSet | StatefulSet | DaemonSet | Job, Pod)
        )
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// A node's status, from the list's health rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeStatus {
    Problem,
    Waiting,
    Healthy,
    /// Done: a completed Job or pod.
    Finished,
    /// Scaled to zero.
    Idle,
    /// No status the list can read (a CronJob, an unknown status word).
    Unknown,
}

/// Where a kind's status is read from in its rows.
#[derive(Debug, Clone, Copy, Default)]
struct StatusColumns {
    status: Option<usize>,
    /// A `ready/total` column, such as a pod's Ready.
    ready: Option<usize>,
}

impl StatusColumns {
    fn of(snapshot: &KindSnapshot) -> Self {
        StatusColumns {
            status: snapshot.columns.iter().position(|c| c.is_status()),
            ready: snapshot
                .columns
                .iter()
                .position(|c| c.role == ColumnRole::Value && c.name.eq_ignore_ascii_case("Ready")),
        }
    }
}

impl NodeStatus {
    fn of_row(row: &Row, columns: StatusColumns) -> Self {
        if let Some(facts) = replica_facts(row) {
            return match facts.health() {
                Health::Red => NodeStatus::Problem,
                Health::Amber => NodeStatus::Waiting,
                Health::Green => NodeStatus::Healthy,
                Health::Grey => NodeStatus::Idle,
            };
        }
        let text = |at: Option<usize>| match at.and_then(|at| row.cells.get(at)) {
            Some(Cell::Text(text)) => Some(&**text),
            _ => None,
        };
        let status = match text(columns.status).map(status_health) {
            Some(StatusHealth::Problem) => NodeStatus::Problem,
            Some(StatusHealth::Waiting) => NodeStatus::Waiting,
            Some(StatusHealth::Healthy) => NodeStatus::Healthy,
            Some(StatusHealth::Finished) => NodeStatus::Finished,
            Some(StatusHealth::Unrecognized) | None => NodeStatus::Unknown,
        };
        // A Running pod with containers not ready is waiting, as the list's Ready cell shows.
        let short = text(columns.ready)
            .and_then(ready_count)
            .is_some_and(|(ready, total)| ready < total);
        match status {
            NodeStatus::Healthy | NodeStatus::Unknown if short => NodeStatus::Waiting,
            other => other,
        }
    }
}

fn replica_facts(row: &Row) -> Option<&ReplicaFacts> {
    row.cells.iter().find_map(|cell| match cell {
        Cell::Replicas(facts) => Some(&**facts),
        _ => None,
    })
}

/// Why a kind is missing from the diagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftOutReason {
    /// The user may not list it in this namespace.
    Denied,
    /// The cluster does not serve it, or the namespace was not found.
    Unavailable,
    /// Its list is not loaded yet, or nothing watches it.
    NotLoaded,
}

/// A kind left out of the diagram, for the note the view shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeftOut {
    pub kind: DiagramKind,
    pub reason: LeftOutReason,
}

/// One object in the tree.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectNode {
    pub kind: DiagramKind,
    /// The object's row: uid and name for opening its detail view.
    pub row: Arc<Row>,
    pub status: NodeStatus,
    /// Whether the group starts collapsed: an empty ReplicaSet or a finished Job.
    pub collapsed: bool,
    pub children: Vec<Node>,
}

/// The pods of a group too large to draw one by one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PodCount {
    pub total: usize,
    pub problem: usize,
    pub waiting: usize,
}

/// What stands for the trees past the node limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Summary {
    /// Objects whose trees are left out.
    pub trees: usize,
    /// Objects left out, their descendants included.
    pub objects: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Object(ObjectNode),
    Pods(PodCount),
    /// The rest of a group's children, past the node limit.
    More(Summary),
}

impl Node {
    /// This node and everything under it.
    fn size(&self) -> usize {
        match self {
            Node::Object(object) => 1 + object.children.iter().map(Node::size).sum::<usize>(),
            Node::Pods(_) | Node::More(_) => 1,
        }
    }
}

/// The ownership tree of one namespace.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Diagram {
    pub namespace: String,
    /// Top-level objects, by kind ([`DiagramKind::ALL`] order) and then name.
    pub roots: Vec<Node>,
    /// Set when the node limit left top-level trees out.
    pub more: Option<Summary>,
    /// Kinds missing from the diagram, in [`DiagramKind::ALL`] order.
    pub left_out: Vec<LeftOut>,
}

impl Diagram {
    /// Nodes in [`Diagram::roots`], all levels.
    pub fn node_count(&self) -> usize {
        self.roots.iter().map(Node::size).sum()
    }
}

/// Builds the tree of `namespace` from the snapshots of the kinds the diagram draws. Snapshots
/// of other kinds are ignored; a kind with no snapshot is noted as not loaded.
pub fn build<'a>(
    namespace: &str,
    snapshots: impl IntoIterator<Item = &'a KindSnapshot>,
) -> Diagram {
    let mut by_kind: [Option<&KindSnapshot>; 7] = [None; 7];
    for snapshot in snapshots {
        if let Some(kind) = DiagramKind::of_kind_id(snapshot.kind.as_str()) {
            by_kind[kind.index()] = Some(snapshot);
        }
    }

    let mut left_out = Vec::new();
    // Every object of the namespace, with its kind and status.
    let mut objects: Vec<(DiagramKind, &Arc<Row>, NodeStatus)> = Vec::new();
    for kind in DiagramKind::ALL {
        let Some(snapshot) = by_kind[kind.index()] else {
            left_out.push(LeftOut {
                kind,
                reason: LeftOutReason::NotLoaded,
            });
            continue;
        };
        if let Some(reason) = left_out_reason(snapshot, namespace) {
            left_out.push(LeftOut { kind, reason });
            continue;
        }
        let columns = StatusColumns::of(snapshot);
        for row in &snapshot.rows[snapshot.namespace_range(namespace)] {
            objects.push((kind, row, NodeStatus::of_row(row, columns)));
        }
    }

    // Each object's parent, found by the controller owner's uid within the namespace.
    let by_uid: HashMap<(DiagramKind, &str), usize> = objects
        .iter()
        .enumerate()
        .map(|(at, (kind, row, _))| ((*kind, &*row.uid), at))
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); objects.len()];
    let mut roots = Vec::new();
    for (at, (kind, row, _)) in objects.iter().enumerate() {
        let parent = row.controller_owner.as_ref().and_then(|owner| {
            let owner_kind = DiagramKind::of_owner(&owner.group, &owner.kind)?;
            if !kind.can_be_owned_by(owner_kind) {
                return None;
            }
            by_uid.get(&(owner_kind, &*owner.uid)).copied()
        });
        match parent {
            Some(parent) => children[parent].push(at),
            None => roots.push(at),
        }
    }
    // Newest ReplicaSet or Job first, so a rollout shows the new revision on top; pods by name.
    for owned in &mut children {
        owned.sort_by(|&a, &b| {
            let (ka, ra, _) = objects[a];
            let (kb, rb, _) = objects[b];
            ka.cmp(&kb)
                .then_with(|| match ka {
                    DiagramKind::ReplicaSet | DiagramKind::Job => rb.created.cmp(&ra.created),
                    _ => std::cmp::Ordering::Equal,
                })
                .then_with(|| ra.name.cmp(&rb.name))
        });
    }
    let forest = Forest { objects, children };

    // Past the node limit, the remaining top-level trees become one summary. Sizes come from the
    // index, so trees left out are never built.
    let mut nodes = Vec::new();
    let mut more = None;
    let mut budget = NODE_LIMIT;
    for (i, &root) in roots.iter().enumerate() {
        if i > 0 && forest.size(root) > budget {
            more = Some(forest.summary(&roots[i..]));
            break;
        }
        nodes.push(forest.node(root, &mut budget));
    }

    Diagram {
        namespace: namespace.to_owned(),
        roots: nodes,
        more,
        left_out,
    }
}

/// Why `snapshot`'s rows cannot be shown for `namespace`, if they cannot.
fn left_out_reason(snapshot: &KindSnapshot, namespace: &str) -> Option<LeftOutReason> {
    let refused = |cause: Option<RefusalCause>| match cause {
        Some(RefusalCause::NotFound) => LeftOutReason::Unavailable,
        _ => LeftOutReason::Denied,
    };
    // A namespace-limited list goes by the namespace itself: the list's overall state can be
    // loading while this namespace is current, and rows held from before an outage stand in
    // for a lane still on its first list.
    if let Some(limit) = &snapshot.limited_to {
        if limit.denied.iter().any(|n| n == namespace) {
            let cause = match &snapshot.state {
                SyncState::Failed { cause, .. } | SyncState::RetryingRefusal { cause, .. } => {
                    *cause
                }
                _ => None,
            };
            return Some(refused(cause));
        }
        let has_rows = !snapshot.namespace_range(namespace).is_empty();
        // No rows and not current: the lane has not listed yet, or its rows were left out for
        // columns that differ.
        return (!has_rows && !limit.is_current(namespace)).then_some(LeftOutReason::NotLoaded);
    }
    match &snapshot.state {
        SyncState::Idle | SyncState::Loading => Some(LeftOutReason::NotLoaded),
        SyncState::Unavailable => Some(LeftOutReason::Unavailable),
        SyncState::Failed { cause, .. } => Some(refused(*cause)),
        // A first list being retried has no rows yet; a later reconnect keeps the last ones.
        SyncState::Reconnecting { .. } | SyncState::RetryingRefusal { .. }
            if snapshot.revision == 0 =>
        {
            Some(LeftOutReason::NotLoaded)
        }
        SyncState::Synced | SyncState::Reconnecting { .. } | SyncState::RetryingRefusal { .. } => {
            None
        }
    }
}

/// The namespace's objects and what each one owns, sorted for drawing.
struct Forest<'a> {
    objects: Vec<(DiagramKind, &'a Arc<Row>, NodeStatus)>,
    children: Vec<Vec<usize>>,
}

impl Forest<'_> {
    /// Whether `at` owns more pods than are drawn one by one.
    fn groups_pods(&self, at: usize) -> bool {
        self.children[at]
            .iter()
            .filter(|&&child| self.objects[child].0 == DiagramKind::Pod)
            .count()
            > POD_GROUP_LIMIT
    }

    /// The nodes the tree of `at` takes when drawn whole.
    fn size(&self, at: usize) -> usize {
        let grouped = self.groups_pods(at);
        let drawn: usize = self.children[at]
            .iter()
            .filter(|&&child| !grouped || self.objects[child].0 != DiagramKind::Pod)
            .map(|&child| self.size(child))
            .sum();
        1 + drawn + usize::from(grouped)
    }

    /// The objects in the tree of `at`.
    fn objects(&self, at: usize) -> usize {
        1 + self.children[at]
            .iter()
            .map(|&child| self.objects(child))
            .sum::<usize>()
    }

    fn summary(&self, trees: &[usize]) -> Summary {
        Summary {
            trees: trees.len(),
            objects: trees.iter().map(|&at| self.objects(at)).sum(),
        }
    }

    /// The node of `at` and what it owns, within `budget` nodes. Children that no longer fit
    /// become one [`Node::More`]; the node itself and a pod count are always drawn.
    fn node(&self, at: usize, budget: &mut usize) -> Node {
        let (kind, row, status) = self.objects[at];
        *budget = budget.saturating_sub(1);
        let grouped = self.groups_pods(at);
        let mut count = PodCount::default();
        let mut drawn = Vec::new();
        let mut left: Vec<usize> = Vec::new();
        for &child in &self.children[at] {
            let (child_kind, _, child_status) = self.objects[child];
            if grouped && child_kind == DiagramKind::Pod {
                count.total += 1;
                match child_status {
                    NodeStatus::Problem => count.problem += 1,
                    NodeStatus::Waiting => count.waiting += 1,
                    _ => {}
                }
            } else if left.is_empty() && self.size(child) <= *budget {
                drawn.push(self.node(child, budget));
            } else {
                left.push(child);
            }
        }
        if !left.is_empty() {
            drawn.push(Node::More(self.summary(&left)));
            *budget = budget.saturating_sub(1);
        }
        if grouped {
            drawn.push(Node::Pods(count));
            *budget = budget.saturating_sub(1);
        }
        let collapsed = match kind {
            // Scaled to zero, not merely showing no pods (pods denied, or not created yet).
            DiagramKind::ReplicaSet => {
                drawn.is_empty()
                    && replica_facts(row)
                        .is_some_and(|facts| facts.desired == 0 && facts.current == 0)
            }
            DiagramKind::Job => status == NodeStatus::Finished,
            _ => false,
        };
        Node::Object(ObjectNode {
            kind,
            row: Arc::clone(row),
            status,
            collapsed,
            children: drawn,
        })
    }
}

#[cfg(test)]
#[path = "diagram_tests.rs"]
mod tests;
