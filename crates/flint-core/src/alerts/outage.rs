//! How the engine follows the outage of a watched cluster: one, from the first check it misses to
//! the next full check, whatever keeps it from being checked.
//!
//! It is told once. When the reason changes afterwards, [`OutageChange::Reason`] says so and
//! nothing is raised. The caller keeps the open outage and hands it back with
//! [`AlertEngine::recall_outage`], so an engine that never saw it (after a restart, or for a
//! context in a new slot) goes on from it: already told, with the same start.

// module-tests: outage_tests.rs

use std::sync::Arc;

use k8s_openapi::jiff::Timestamp;

use super::{
    AlertEngine, AlertEvent, ClusterLimitReached, ClusterSnapshot, ClusterState, CoverageLoss,
    Policy, Status,
};

/// What happened to an outage already told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutageChange {
    /// It goes on for another reason.
    Reason(CoverageLoss),
    /// It is over without a recovery: nothing watches the cluster any more.
    Ended,
}

impl AlertEngine {
    /// Goes on from an outage of `cluster` told at `since` for `reason`. Does nothing if it is
    /// known already, or if this engine is full.
    pub fn recall_outage(&mut self, cluster: &Arc<str>, since: Timestamp, reason: CoverageLoss) {
        if self.admit(cluster, since).is_err() {
            return;
        }
        let Some(state) = self.clusters.get_mut(cluster) else {
            return;
        };
        if state.unavailable_reported {
            return;
        }
        state.unavailable_reported = true;
        state.unavailable_announced = Some(since);
        state.unavailable_since = Some(since);
        state.outage_reason = Some(reason);
        state.kept = true;
        // What was read before is not known: a partial pass proves no recovery.
        state.verified_any = true;
    }

    /// Starts `cluster` over, as [`Self::forget`] does, but for its outage: the same cluster in a
    /// new slot was not checked meanwhile.
    pub fn restart(&mut self, cluster: &Arc<str>, now: Timestamp) {
        let old = self.clusters.get(cluster).filter(|state| state.kept);
        let old = old.map(|state| {
            (
                state.unavailable_since,
                state.unavailable_reported,
                state.unavailable_announced,
                state.outage_reason,
                state.unknown_since,
            )
        });
        self.forget(cluster);
        let Some((since @ Some(_), reported, announced, reason, unknown)) = old else {
            return;
        };
        let mut state = ClusterState::new(now);
        state.kept = true;
        state.verified_any = true;
        state.unavailable_since = since;
        state.unavailable_reported = reported;
        state.unavailable_announced = announced;
        state.outage_reason = reason;
        state.unknown_since = unknown;
        self.clusters.insert(Arc::clone(cluster), state);
    }

    /// Ends the outage of `cluster` without a recovery: its watch was stopped.
    pub fn end_outage(&mut self, cluster: &str) {
        if let Some(state) = self.clusters.get_mut(cluster) {
            state.end_outage();
        }
    }

    /// [`Self::observe_coverage_loss`] while it is not known whether to tell anyone: the outage
    /// starts and runs, and is told by the first pass missed once that is known.
    pub fn observe_untold_loss(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        snapshot: ClusterSnapshot<'_>,
        reason: CoverageLoss,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        self.observe_pass(cluster, now, snapshot, Policy::KeptUntold(reason))
    }

    /// Whether an outage of `cluster` runs under Keep Watching, told or not.
    pub fn has_outage(&self, cluster: &str) -> bool {
        (self.clusters.get(cluster))
            .is_some_and(|state| state.kept && state.unavailable_since.is_some())
    }

    /// [`Self::mark_unknown`] of a cluster of which nothing is known from `now` on. Its outage stays,
    /// and the time until the next pass that knows something does not count for its grace.
    pub fn pause(&mut self, cluster: &str, now: Timestamp) {
        if let Some(state) = self.clusters.get_mut(cluster) {
            state.mark_groups_unknown();
            state.pause(now);
        }
    }

    /// The caller holds no open outage of `cluster`: one this engine told of is over, and another
    /// starts with the next check missed.
    pub fn let_go_of_outage(&mut self, cluster: &str) {
        if let Some(state) = self.clusters.get_mut(cluster)
            && state.unavailable_reported
            && state.outage_reason.take().is_some()
        {
            state.unavailable_reported = false;
            state.unavailable_since = None;
            state.unavailable_announced = None;
        }
    }

    /// Takes what happened to `cluster`'s outage since the last call.
    pub fn take_outage_changes(&mut self, cluster: &str) -> Vec<OutageChange> {
        self.clusters
            .get_mut(cluster)
            .map_or_else(Vec::new, |state| std::mem::take(&mut state.outage_changes))
    }
}

impl ClusterState {
    pub(super) fn mark_groups_unknown(&mut self) {
        for entry in self.tracked.values_mut() {
            entry.status = Status::Unknown;
        }
    }

    /// Nothing is known of the cluster from `now` on.
    pub(super) fn pause(&mut self, now: Timestamp) {
        self.unknown_since.get_or_insert(now);
    }

    /// Something is known again: the grace goes on where it was.
    pub(super) fn go_on(&mut self, now: Timestamp) {
        if let Some(paused) = self.unknown_since.take()
            && let Some(since) = &mut self.unavailable_since
        {
            *since += now.duration_since(paused);
        }
    }

    /// Notes a check missed: the outage starts, or goes on for `reason`.
    pub(super) fn miss(&mut self, now: Timestamp, reason: Option<CoverageLoss>) {
        self.unavailable_since.get_or_insert(now);
        if let Some(reason) = reason {
            self.follow_reason(reason);
        }
    }

    /// Notes why an outage already told goes on.
    fn follow_reason(&mut self, reason: CoverageLoss) {
        if self.unavailable_reported && self.outage_reason != Some(reason) {
            self.outage_reason = Some(reason);
            self.outage_changes.push(OutageChange::Reason(reason));
        }
    }

    pub(super) fn end_outage(&mut self) {
        self.unavailable_since = None;
        if self.unavailable_reported && self.outage_reason.take().is_some() {
            self.unavailable_reported = false;
            self.outage_changes.push(OutageChange::Ended);
        }
    }
}

#[cfg(test)]
#[path = "outage_tests.rs"]
mod tests;
