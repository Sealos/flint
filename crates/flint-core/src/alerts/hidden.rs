//! Groups a suppression hides.
//!
//! A hidden group is an ordinary tracked group with the same hold-down, cooldown, unknown and
//! recovery rules. It is only marked hidden, and what happens to it is a [`HiddenChange`] for the
//! inbox and never an [`AlertEvent`](super::AlertEvent). Whether a person was told of it lives
//! with its inbox entry, which is saved and handed back by [`AlertEngine::recall`], so a restart
//! gives the same answer. Neither the expiry of a suppression nor how it ended matters.
//!
//! | The group | While hidden | Once nothing hides it |
//! |---|---|---|
//! | was told, and goes on | its entry is suppressed | the entry is open again, nothing is sent |
//! | was told, and a problem not hidden before joins while others stay hidden | | raised |
//! | was not told: it started while hidden, waited for permission to notify, or was there at the first check | its entry says it was not sent | raised |
//! | recovered for the whole cooldown | its entry is over, nothing is sent | a later one is raised |
//! | cannot be checked | unknown, no cooldown runs | as above, from the first check that can |
//! | is within its hold-down | not listed | the hold-down goes on, then raised |
//!
//! A snooze and a person's acknowledgement stay with the entry throughout.

// module-tests: hidden_tests.rs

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
        /// A person was told of it, on its own or in a summary.
        told: bool,
    },
    /// It stayed clear for the whole cooldown while hidden.
    Recovered(AlertKey),
    /// Nothing hides it any more. It is open and has no alert of its own from this pass.
    Returned {
        key: AlertKey,
        /// It was told before. Otherwise only a summary counts it.
        told: bool,
    },
}

/// How a hidden group met a pass that shows it.
pub(super) enum Met {
    /// It goes on as tracked.
    Known,
    /// It is to be raised as a new one.
    Raise,
}

impl AlertEngine {
    /// Goes on with the groups of `cluster` the inbox lists as suppressed, each with whether a
    /// person was told of it. Call before a pass that can read the cluster is observed.
    pub fn recall<'a>(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        listed: impl IntoIterator<Item = (&'a AlertKey, bool)>,
    ) {
        let mut listed = listed.into_iter().peekable();
        // Past the cluster limit, the pass itself reports it.
        if listed.peek().is_none() || self.admit(cluster, now).is_err() {
            return;
        }
        let Some(state) = self.clusters.get_mut(cluster) else {
            return;
        };
        for (key, told) in listed {
            let has_room = state.has_room_to_hide();
            match state.tracked.get_mut(key) {
                Some(entry) if entry.hidden => entry.told = told,
                Some(_) => state.changes.push(HiddenChange::Returned {
                    key: key.clone(),
                    told: true,
                }),
                None if has_room => {
                    let entry = Tracked {
                        status: Status::Unknown,
                        raised: told,
                        told,
                        hidden: true,
                        affected: 1,
                        summary: summary_of(key.kind, None),
                    };
                    state.tracked.insert(Arc::new(key.clone()), entry);
                }
                None => {}
            }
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
            told: false,
            hidden: true,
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
        if !entry.told || joined {
            return Met::Raise;
        }
        entry.hidden = false;
        changes.push(HiddenChange::Returned {
            key: key.clone(),
            told: true,
        });
    } else if !group.visible && !entry.hidden {
        entry.hidden = true;
        changes.push(HiddenChange::Hid {
            alert: alert(cluster, key.clone(), entry),
            told: entry.told,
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
