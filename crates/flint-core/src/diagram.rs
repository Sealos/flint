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
//! [`NODE_LIMIT`] nodes the remaining top-level objects become one summary node. Status comes
//! from the list code's own health rules ([`ReplicaFacts::health`] and [`status_health`]).
//!
//! [`build`] makes no API requests: it is a pure function over snapshots.

// module-tests: diagram_tests.rs

use std::collections::HashMap;
use std::sync::Arc;

use crate::problems::{StatusHealth, status_health};
use crate::replicas::{Health, ReplicaFacts};
use crate::store::{KindSnapshot, RefusalCause, SyncState};
use crate::table::{Cell, Row};

/// A group with more pods than this carries a count instead of every pod.
pub const POD_GROUP_LIMIT: usize = 50;

/// The most nodes a diagram holds before the remaining top-level objects become one summary
/// node. Whole top-level trees are kept or summarized, never cut in half; the first one is
/// always kept. With pod groups capped, a Deployment with its ten kept ReplicaSets stays near
/// 520 nodes, so the first tree can pass the limit by about that much.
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

impl NodeStatus {
    fn of_row(row: &Row, status_column: Option<usize>) -> Self {
        if let Some(facts) = replica_facts(row) {
            return match facts.health() {
                Health::Red => NodeStatus::Problem,
                Health::Amber => NodeStatus::Waiting,
                Health::Green => NodeStatus::Healthy,
                Health::Grey => NodeStatus::Idle,
            };
        }
        match status_column.and_then(|at| row.cells.get(at)) {
            Some(Cell::Text(text)) => match status_health(text) {
                StatusHealth::Problem => NodeStatus::Problem,
                StatusHealth::Waiting => NodeStatus::Waiting,
                StatusHealth::Healthy => NodeStatus::Healthy,
                StatusHealth::Finished => NodeStatus::Finished,
                StatusHealth::Unrecognized => NodeStatus::Unknown,
            },
            _ => NodeStatus::Unknown,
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
    /// The cluster does not serve it.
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

/// What stands for the top-level objects past the node limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Summary {
    /// Top-level objects left out.
    pub top_level: usize,
    /// Objects left out, their descendants included.
    pub objects: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Object(ObjectNode),
    Pods(PodCount),
}

impl Node {
    /// This node and everything under it.
    fn size(&self) -> usize {
        match self {
            Node::Object(object) => 1 + object.children.iter().map(Node::size).sum::<usize>(),
            Node::Pods(_) => 1,
        }
    }

    /// The objects this node stands for, its descendants included.
    fn objects(&self) -> usize {
        match self {
            Node::Object(object) => 1 + object.children.iter().map(Node::objects).sum::<usize>(),
            Node::Pods(count) => count.total,
        }
    }
}

/// The ownership tree of one namespace.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Diagram {
    pub namespace: String,
    /// Top-level objects, by kind ([`DiagramKind::ALL`] order) and then name.
    pub roots: Vec<Node>,
    /// Set when the node limit left top-level objects out.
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
        let status_column = snapshot.columns.iter().position(|c| c.is_status());
        for row in &snapshot.rows[snapshot.namespace_range(namespace)] {
            objects.push((kind, row, NodeStatus::of_row(row, status_column)));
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

    let mut nodes: Vec<Node> = roots
        .iter()
        .map(|&at| node(at, &objects, &children))
        .collect();

    // Past the node limit, the remaining top-level trees become one summary node.
    let mut more = None;
    let mut used = 0;
    let mut keep = nodes.len();
    for (at, node) in nodes.iter().enumerate() {
        let size = node.size();
        if at > 0 && used + size > NODE_LIMIT {
            keep = at;
            break;
        }
        used += size;
    }
    if keep < nodes.len() {
        let rest = nodes.split_off(keep);
        more = Some(Summary {
            top_level: rest.len(),
            objects: rest.iter().map(Node::objects).sum(),
        });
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
    match &snapshot.state {
        SyncState::Idle | SyncState::Loading => return Some(LeftOutReason::NotLoaded),
        SyncState::Unavailable => return Some(LeftOutReason::Unavailable),
        SyncState::Failed {
            cause: Some(RefusalCause::NotFound),
            ..
        } => return Some(LeftOutReason::Unavailable),
        SyncState::Failed { .. } => return Some(LeftOutReason::Denied),
        SyncState::Synced | SyncState::Reconnecting { .. } | SyncState::RetryingRefusal { .. } => {}
    }
    if let Some(limit) = &snapshot.limited_to {
        if limit.denied.iter().any(|n| n == namespace) {
            return Some(LeftOutReason::Denied);
        }
        if !limit.listed.iter().any(|n| n == namespace) {
            return Some(LeftOutReason::NotLoaded);
        }
    }
    None
}

/// The node of `objects[at]` and everything it owns.
fn node(
    at: usize,
    objects: &[(DiagramKind, &Arc<Row>, NodeStatus)],
    children: &[Vec<usize>],
) -> Node {
    let (kind, row, status) = objects[at];
    let mut owned: Vec<usize> = children[at].clone();
    // Newest ReplicaSet or Job first, so a rollout shows the new revision on top; pods by name.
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
    let pods = owned
        .iter()
        .filter(|&&child| objects[child].0 == DiagramKind::Pod)
        .count();
    let children: Vec<Node> = if pods > POD_GROUP_LIMIT {
        let mut count = PodCount::default();
        let mut rest = Vec::new();
        for &child in &owned {
            let (child_kind, _, child_status) = objects[child];
            if child_kind != DiagramKind::Pod {
                rest.push(node(child, objects, children));
                continue;
            }
            count.total += 1;
            match child_status {
                NodeStatus::Problem => count.problem += 1,
                NodeStatus::Waiting => count.waiting += 1,
                _ => {}
            }
        }
        rest.push(Node::Pods(count));
        rest
    } else {
        owned
            .iter()
            .map(|&child| node(child, objects, children))
            .collect()
    };
    let collapsed = match kind {
        DiagramKind::ReplicaSet => children.is_empty(),
        DiagramKind::Job => status == NodeStatus::Finished,
        _ => false,
    };
    Node::Object(ObjectNode {
        kind,
        row: Arc::clone(row),
        status,
        collapsed,
        children,
    })
}

#[cfg(test)]
#[path = "diagram_tests.rs"]
mod tests;
