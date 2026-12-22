//! Groups a suppression hides.
//!
//! A hidden group is an ordinary tracked group with the same hold-down, cooldown, unknown and
//! recovery rules. It is only marked hidden, and what happens to it is a [`HiddenChange`] for the
//! inbox and never an [`AlertEvent`](super::AlertEvent).
//!
//! The inbox marks the entry of a hidden group as suppressed, and saves that. An alert goes on in
//! silence only if, at the moment a person ended the suppression, Flint saw that it hid the group
//! and nothing else did: then the mark is cleared and the group shows ([`AlertEngine::open_again`]).
//! In every other case it stays hidden, and the first check that shows it tells it again, once.
//! That holds however late the check comes, and after a restart: [`AlertEngine::recall`] hands the
//! marks over.
//!
//! | The group | While hidden | Shows again: a person ended the suppression and Flint saw what it hid | Shows again: it expired, or was ended unseen |
//! |---|---|---|---|
//! | had its own alert, and goes on | its entry is marked | the entry is open again as it was left, nothing is sent | raised as a new alert |
//! | the same, snoozed | the snooze runs on | snoozed until its time | raised as a new alert, not snoozed |
//! | the same, acknowledged before or while hidden | stays acknowledged | stays acknowledged | raised as a new alert, not acknowledged |
//! | had its own alert, and a problem nothing hides joins it | | raised when it joins | raised when it joins |
//! | only a part of it is hidden | what shows has its own cooldown: back within it, nothing changes | the same | the same |
//! | had no alert of its own: it started while hidden, waited for permission to notify, was there at the first check, or only a summary told it | its entry says it was not sent | raised | raised |
//! | recovered for the whole cooldown | its entry is over, nothing is sent | a later one is raised | a later one is raised |
//! | cannot be checked | unknown, no cooldown runs | as above, from the first check that can | as above |
//! | is within its hold-down | not listed | the hold-down goes on, then raised | the same |
//!
//! Ended unseen: while the cluster or that kind of problem cannot be read, before the first check
//! after a restart, or for a context that points at another server now.

// module-tests: hidden_tests.rs

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;

use k8s_openapi::jiff::Timestamp;

use super::{
    Alert, AlertEngine, AlertKey, ClusterState, Coverage, KeyRef, MAX_TRACKED_PER_CLUSTER,
    ReadPass, Seen, Status, Tracked, alert, tracking_limit,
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
    /// alert of its own. Call before a pass that can read the cluster is observed.
    pub fn recall<'a>(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        marked: impl IntoIterator<Item = (&'a AlertKey, bool)>,
    ) {
        let mut marked = marked.into_iter().peekable();
        // Past the cluster limit, the pass itself reports it.
        if marked.peek().is_none() || self.admit(cluster, now).is_err() {
            return;
        }
        let Some(state) = self.clusters.get_mut(cluster) else {
            return;
        };
        for (key, told) in marked {
            match state.tracked.get_mut(key) {
                Some(entry) if entry.hidden => entry.raised = told,
                Some(_) => {}
                // Also past the bound on hidden groups: without it, the first check would take the
                // group as one that was there before. The inbox bounds the marks.
                None => {
                    let entry = Tracked {
                        status: Status::Unknown,
                        raised: told,
                        hidden: true,
                        affected: 1,
                        summary: summary_of(key.kind, None),
                    };
                    state.tracked.insert(Arc::new(key.clone()), entry);
                }
            }
        }
    }

    /// Goes on with the alerts the inbox lists as open on `cluster`, each with whether it was told
    /// on its own. Before the first check of its kind here, after a restart or once the cluster is
    /// watched again, its problem may have cleared unseen: then it recovers like any other. After
    /// that check the engine knows best. Call as [`Self::recall`].
    pub fn recall_open<'a>(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        open: impl IntoIterator<Item = (&'a AlertKey, bool)>,
    ) {
        let mut open = open.into_iter().peekable();
        if open.peek().is_none() || self.admit(cluster, now).is_err() {
            return;
        }
        let Some(state) = self.clusters.get_mut(cluster) else {
            return;
        };
        // Hidden groups have their own bound.
        let mut followed = state.tracked.len() - state.hidden_count();
        for (key, raised) in open {
            let room = followed < tracking_limit(key.kind.severity());
            if room && !state.baselined.contains(&key.kind) && !state.tracked.contains_key(key) {
                let entry = Tracked {
                    status: Status::Unknown,
                    raised,
                    hidden: false,
                    affected: 1,
                    summary: summary_of(key.kind, None),
                };
                state.tracked.insert(Arc::new(key.clone()), entry);
                followed += 1;
            }
        }
    }

    /// Whether the group `key` of `cluster` is followed here as hidden.
    pub fn hides(&self, cluster: &str, key: &AlertKey) -> bool {
        let state = self.clusters.get(cluster);
        state.is_some_and(|state| state.tracked.get(key).is_some_and(|entry| entry.hidden))
    }

    /// A person ended the suppression that alone hid the group `key`: it goes on as one that
    /// shows. If it had no alert of its own it stays hidden, and is told once it shows.
    pub fn open_again(&mut self, cluster: &str, key: &AlertKey) {
        let state = self.clusters.get_mut(cluster);
        if let Some(entry) = state.and_then(|state| state.tracked.get_mut(key)) {
            entry.hidden &= !entry.raised;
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
        return Met::Raise;
    }
    if !group.visible && !entry.hidden {
        entry.hidden = true;
        changes.push(HiddenChange::Hid {
            alert: alert(cluster, key.clone(), entry),
            told: entry.raised,
        });
    }
    Met::Known
}

/// Keeps [`ClusterState::beside`] in line with `pass`. A group stays in it until it is over, or
/// until something that showed is hidden now: then all of it is.
pub(super) fn keep_cooldowns(
    state: &mut ClusterState,
    cluster: &Arc<str>,
    pass: &ReadPass<'_>,
    coverage: &Coverage<'_>,
) {
    if state.beside.is_empty() && pass.hidden.is_empty() {
        return;
    }
    let mut groups: HashMap<KeyRef<'_>, [HashSet<u64>; 2]> = HashMap::new();
    for (problem, shows) in pass.all() {
        if *problem.id.cluster == **cluster && problem.owner_known {
            let group = groups.entry(KeyRef::of_problem(problem)).or_default();
            group[usize::from(shows)].insert(mark(&problem.id));
        }
    }
    let checked = |key: &AlertKey| !coverage.unchecked.contains(&key.kind);
    state.beside.retain(|key, before| {
        let tracked = state.tracked.get(key).is_some_and(|entry| !entry.hidden);
        let now = groups.get(&key.borrowed());
        tracked
            && (!checked(key)
                || now
                    .is_none_or(|[hidden, shown]| !shown.is_empty() || hidden.is_disjoint(before)))
    });
    for (key, [hidden, shown]) in groups {
        if shown.is_empty() {
            continue;
        }
        let key = key.to_key();
        if !hidden.is_empty() || state.beside.contains_key(&key) {
            state.beside.insert(key, shown);
        }
    }
}

/// Stands for a problem's identity without copying its names.
fn mark(id: &ProblemId) -> u64 {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
#[path = "hidden_tests.rs"]
mod tests;
