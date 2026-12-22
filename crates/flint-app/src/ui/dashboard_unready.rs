//! Cordoned and NotReady nodes in "Capacity left": no new pod can use what they have free, so it
//! comes out of the headline, and the node table marks them.

// module-tests: dashboard_tests.rs

use std::collections::HashMap;

use flint_core::telemetry::{ClusterCapacity, UnreadyNode, UsageRead};

use super::cleaned;
use super::overview::{CapacityPanel, capacity_panel};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnreadyNodes {
    /// Says what the headline figures leave out. `None` while every node takes pods.
    pub note: Option<String>,
    /// Why each such node takes none, by the name its row in the node table shows.
    pub marks: HashMap<String, &'static str>,
}

/// Sets what each card of `panel` has left to what the nodes that take pods have left. The other
/// figures of a card stay those of every node.
pub fn leave_out(
    panel: &mut CapacityPanel,
    capacity: Option<&ClusterCapacity>,
    unready: &[UnreadyNode],
) -> UnreadyNodes {
    let (CapacityPanel::Known { cards, .. }, Some(capacity)) = (panel, capacity) else {
        return UnreadyNodes::default();
    };
    if unready.is_empty() {
        return UnreadyNodes::default();
    }
    let usable = capacity.without(unready);
    if let CapacityPanel::Known { cards: left, .. } =
        capacity_panel(Some(&usable), &UsageRead::Waiting)
    {
        for (card, left) in cards.iter_mut().zip(*left) {
            card.left = left.left;
        }
    }
    let marks = unready
        .iter()
        .map(|node| (cleaned(&node.name), mark(node)))
        .collect();
    UnreadyNodes {
        note: Some(note(unready.len(), usable.nodes.is_empty())),
        marks,
    }
}

fn mark(node: &UnreadyNode) -> &'static str {
    match (node.cordoned, node.not_ready) {
        (true, true) => "Cordoned, NotReady",
        (true, false) => "Cordoned",
        _ => "NotReady",
    }
}

fn note(left_out: usize, none_usable: bool) -> String {
    if none_usable {
        return "No node can take new pods: every node is cordoned or NotReady.".to_owned();
    }
    let nodes = if left_out == 1 { "node" } else { "nodes" };
    format!(
        "What is left excludes {left_out} cordoned or NotReady {nodes}. The other figures count \
         every node."
    )
}
