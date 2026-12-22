//! Groups a suppression hides.
//!
//! A hidden group is an ordinary tracked group with the same hold-down, cooldown, unknown and
//! recovery rules. It is only marked hidden, and what happens to it is a [`HiddenChange`] for the
//! inbox and never an [`AlertEvent`](super::AlertEvent).
//!
//! The inbox marks the entry of a hidden group as suppressed, and saves that. A person who ends
//! the suppression clears the mark at once; one that expires clears nothing. So the first check
//! that shows the group again finds in the mark how it ended, however late it comes and also after
//! a restart: [`AlertEngine::recall`] hands it over.
//!
//! | The group | While hidden | Shows again: ended by a person | Shows again: expired |
//! |---|---|---|---|
//! | had its own alert, and goes on | its entry is marked | the entry is open again as it was left, nothing is sent | raised as a new alert |
//! | the same, snoozed | the snooze runs on | snoozed until its time | raised as a new alert, not snoozed |
//! | the same, acknowledged before or while hidden | stays acknowledged | stays acknowledged | raised as a new alert, not acknowledged |
//! | had its own alert, and a problem not hidden before joins while others stay hidden | | raised | raised |
//! | had no alert of its own: it started while hidden, waited for permission to notify, was there at the first check, or only a summary told it | its entry says it was not sent | raised | raised |
//! | recovered for the whole cooldown | its entry is over, nothing is sent | a later one is raised | a later one is raised |
//! | cannot be checked | unknown, no cooldown runs | as above, from the first check that can | as above |
//! | is within its hold-down | not listed | the hold-down goes on, then raised | the same |

// module-tests: hidden_tests.rs

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;

use k8s_openapi::jiff::Timestamp;

use super::{
    Alert, AlertEngine, AlertKey, ClusterState, MAX_TRACKED_PER_CLUSTER, Seen, Status, Tracked,
    alert,
};
use crate::problems::{ProblemId, summary_of};

/// What happened to a group a suppression hides, or hid until this pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HiddenChange {
    /// It is hidden from now on.
    Hid {
        alert: Alert,
        /// It had an alert of its own.
        told: bool,
    },
    /// It stayed clear for the whole cooldown while hidden.
    Recovered(AlertKey),
    /// Nothing hides it any more and it is due, but only a summary counts it.
    Summarised(AlertKey),
}

/// How a hidden group met a pass that shows it.
pub(super) enum Met {
    /// It goes on as tracked.
    Known,
    /// It is to be raised as a new one.
    Raise,
}

impl AlertEngine {
    /// Hands over what the inbox marks as suppressed on `cluster`, each with whether it had an
    /// alert of its own. Call before a pass that can read the cluster is observed. A group hidden
    /// here that is not `marked` had its suppression ended by a person.
    pub fn recall<'a>(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        marked: impl IntoIterator<Item = (&'a AlertKey, bool)>,
    ) {
        let marked: HashMap<&AlertKey, bool> = marked.into_iter().collect();
        // Past the cluster limit, the pass itself reports it.
        if !marked.is_empty() && self.admit(cluster, now).is_err() {
            return;
        }
        let Some(state) = self.clusters.get_mut(cluster) else {
            return;
        };
        let hidden = state.tracked.iter_mut().filter(|(_, entry)| entry.hidden);
        for (key, entry) in hidden {
            let told = marked.get(&**key);
            entry.ended = told.is_none();
            entry.raised = told.copied().unwrap_or(entry.raised);
        }
        for (key, told) in marked {
            if state.tracked.contains_key(key) || !state.has_room_to_hide() {
                continue;
            }
            let entry = Tracked {
                status: Status::Unknown,
                raised: told,
                hidden: true,
                ended: false,
                affected: 1,
                summary: summary_of(key.kind, None),
            };
            state.tracked.insert(Arc::new(key.clone()), entry);
        }
    }

    /// What happened to the hidden groups of `cluster` since this was last asked, in order. It
    /// comes before the events of the same pass.
    pub fn take_hidden_changes(&mut self, cluster: &str) -> Vec<HiddenChange> {
        self.clusters
            .get_mut(cluster)
            .map(|state| std::mem::take(&mut state.changes))
            .unwrap_or_default()
    }
}

impl ClusterState {
    pub(super) fn hidden_count(&self) -> usize {
        self.tracked.values().filter(|entry| entry.hidden).count()
    }

    /// Hidden groups have their own bound, so they never keep out one that shows.
    fn has_room_to_hide(&self) -> bool {
        self.hidden_count() < MAX_TRACKED_PER_CLUSTER
    }

    /// Tracks a group first seen while hidden.
    pub(super) fn hide_new(&mut self, cluster: &Arc<str>, key: AlertKey, group: &Seen) {
        if !self.has_room_to_hide() {
            return;
        }
        let entry = Tracked {
            status: Status::Open,
            raised: false,
            hidden: true,
            ended: false,
            affected: group.affected,
            summary: group.summary,
        };
        self.changes.push(HiddenChange::Hid {
            alert: alert(cluster, key.clone(), &entry),
            told: false,
        });
        self.tracked.insert(Arc::new(key), entry);
    }
}

/// Follows a tracked group's `entry` as a pass sees it as `group`.
pub(super) fn meet(
    cluster: &Arc<str>,
    key: &AlertKey,
    entry: &mut Tracked,
    group: &Seen,
    changes: &mut Vec<HiddenChange>,
) -> Met {
    if group.visible && entry.hidden {
        // Part of it is still hidden, and what shows was not: another problem joined.
        let joined = group.partly_hidden && group.stranger;
        if !entry.raised || !entry.ended || joined {
            return Met::Raise;
        }
        entry.hidden = false;
    } else if !group.visible && (!entry.hidden || entry.ended) {
        // Also when another suppression hides what a person just stopped hiding.
        (entry.hidden, entry.ended) = (true, false);
        changes.push(HiddenChange::Hid {
            alert: alert(cluster, key.clone(), entry),
            told: entry.raised,
        });
    }
    Met::Known
}

/// Stands for a problem's identity without copying its names.
pub(super) fn mark(id: &ProblemId) -> u64 {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
#[path = "hidden_tests.rs"]
mod tests;
