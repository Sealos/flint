//! What an engine remembers of the groups a suppression hides.
//!
//! Hiding a group is not a recovery: it leaves the tracked groups without a resolution. What
//! happens when it shows again depends on why:
//!
//! - **The suppression expired.** It is raised again: the planned time is over and the problem is
//!   still there.
//! - **The suppression was ended early**, by a person looking at it. A problem already known is
//!   tracked again as it was, with no new alert, so its recovery is still reported. One that
//!   started while it was hidden was never told, so it is raised.
//!
//! A group hidden at the first check of its kind was there before, so it is known, like the rest
//! of that baseline.

// module-tests: hidden_tests.rs

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use k8s_openapi::jiff::Timestamp;

use super::{
    AlertConfig, AlertEngine, AlertKey, ClusterState, Coverage, KeyRef, MAX_TRACKED_PER_CLUSTER,
    ReadPass, Status, Tracked, tracking_limit,
};
use crate::problems::{Problem, ProblemId, summary_of};

/// The groups of one cluster that a suppression hides, as they were when it hid them.
#[derive(Clone, Debug, Default)]
pub(super) struct HiddenAlerts {
    groups: HashMap<Arc<AlertKey>, HiddenGroup>,
    /// Those tracked again since [`AlertEngine::take_returned`].
    returned: Vec<AlertKey>,
}

#[derive(Clone, Debug)]
struct HiddenGroup {
    entry: Tracked,
    /// The problems hidden under it, and when each suppression expires.
    until: HashMap<ProblemId, Timestamp>,
    /// The pass being judged says it is hidden.
    hidden_now: bool,
    /// Since when it is neither hidden nor shown.
    clear_since: Option<Timestamp>,
}

impl HiddenAlerts {
    /// The cluster cannot be read, so no group is known to be clear.
    pub(super) fn mark_unknown(&mut self) {
        for group in self.groups.values_mut() {
            group.clear_since = None;
        }
    }
}

impl AlertEngine {
    /// Hides the groups `keys` of `cluster` before a pass at `now` is observed, sending no
    /// resolution. `hidden` are the problems hidden and when each counts again. A group with no
    /// problem there is forgotten, and raised if it shows again.
    pub fn suppress<'a>(
        &mut self,
        cluster: &Arc<str>,
        now: Timestamp,
        keys: &[AlertKey],
        hidden: impl IntoIterator<Item = (&'a Problem, Timestamp)>,
    ) {
        // The first check of a cluster can already hide something. Past the cluster limit, the
        // pass itself reports it.
        if keys.is_empty() || self.admit(cluster, now).is_err() {
            return;
        }
        let Some(state) = self.clusters.get_mut(cluster) else {
            return;
        };
        let mut problems: HashMap<KeyRef<'_>, Vec<(&ProblemId, Timestamp)>> = HashMap::new();
        for (problem, until) in hidden {
            let group = problems.entry(KeyRef::of_problem(problem)).or_default();
            group.push((&problem.id, until));
        }
        for key in keys {
            let problems = problems.remove(&key.borrowed()).unwrap_or_default();
            state.hide(key, &problems, self.config.alert_on_existing);
        }
    }

    /// The groups of `cluster` tracked again without an alert since this was last asked, because
    /// their suppression was ended early.
    pub fn take_returned(&mut self, cluster: &str) -> Vec<AlertKey> {
        self.clusters
            .get_mut(cluster)
            .map(|state| std::mem::take(&mut state.hidden.returned))
            .unwrap_or_default()
    }
}

impl ClusterState {
    fn hide(&mut self, key: &AlertKey, problems: &[(&ProblemId, Timestamp)], existing: bool) {
        let tracked = self.tracked.remove_entry(key);
        if problems.is_empty() {
            self.hidden.groups.remove(key);
            return;
        }
        let until = || {
            problems
                .iter()
                .map(|(id, at)| ((*id).clone(), *at))
                .collect()
        };
        if let Some(group) = self.hidden.groups.get_mut(key) {
            // Copied only when it changed: a rule can hide thousands of pods for days.
            let same = group.until.len() == problems.len()
                && problems
                    .iter()
                    .all(|(id, at)| group.until.get(id) == Some(at));
            if !same {
                group.until = until();
            }
            group.hidden_now = true;
            group.clear_since = None;
            return;
        }
        let (key, entry) = match tracked {
            Some(known) => known,
            None if !existing && !self.baselined.contains(&key.kind) => {
                let entry = Tracked {
                    status: Status::Unknown,
                    raised: false,
                    affected: 0,
                    summary: summary_of(key.kind, None),
                };
                (Arc::new(key.clone()), entry)
            }
            // It started while hidden: nothing is known of it, so it is raised once it shows.
            None => return,
        };
        if self.hidden.groups.len() < MAX_TRACKED_PER_CLUSTER {
            let group = HiddenGroup {
                entry,
                until: until(),
                hidden_now: true,
                clear_since: None,
            };
            self.hidden.groups.insert(key, group);
        }
    }
}

/// Tracks again each hidden group that `pass` shows because its suppression was ended early, and
/// lets go of those that show for another reason or stayed clear for the whole cooldown.
pub(super) fn settle(
    state: &mut ClusterState,
    cluster: &Arc<str>,
    pass: &ReadPass<'_>,
    coverage: &Coverage<'_>,
    unverified: &HashSet<&AlertKey>,
    now: Timestamp,
    config: &AlertConfig,
) {
    if state.hidden.groups.is_empty() {
        return;
    }
    let mut shown: HashMap<KeyRef<'_>, Vec<&ProblemId>> = HashMap::new();
    for problem in pass.problems {
        if *problem.id.cluster == **cluster
            && problem.owner_known
            && !coverage.unchecked.contains(&problem.kind())
        {
            let group = shown.entry(KeyRef::of_problem(problem)).or_default();
            group.push(&problem.id);
        }
    }
    let mut back = Vec::new();
    state.hidden.groups.retain(|key, group| {
        if std::mem::take(&mut group.hidden_now) {
            return true;
        }
        if let Some(ids) = shown.get(&key.borrowed()) {
            // Any problem that was not hidden is another one, and one whose suppression ran out
            // is due again: either raises the group.
            if ids
                .iter()
                .all(|id| group.until.get(*id).is_some_and(|until| now < *until))
            {
                back.push((Arc::clone(key), group.entry));
            }
            return false;
        }
        if coverage.unchecked.contains(&key.kind)
            || unverified.contains(&**key)
            || coverage.may_hide(key)
        {
            group.clear_since = None;
            return true;
        }
        let since = *group.clear_since.get_or_insert(now);
        now.duration_since(since) < config.cooldown
    });
    for (key, entry) in back {
        // Without room, it is reported as any other group that does not fit.
        if state.tracked.len() < tracking_limit(key.kind.severity()) {
            state.hidden.returned.push(AlertKey::clone(&key));
            let status = Status::Open;
            state.tracked.insert(key, Tracked { status, ..entry });
        }
    }
}

#[cfg(test)]
#[path = "hidden_tests.rs"]
mod tests;
