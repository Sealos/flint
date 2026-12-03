//! Which discovered kinds have held objects since the cluster was opened (ADR-0019).

use std::collections::{HashMap, HashSet};

use crate::{KindId, NavEntry, SyncState};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KindUse {
    #[default]
    Unknown,
    InUse,
    NotInUse,
}

/// What a watch holds of one kind, read without a request ([`crate::CoreHandle::object_counts`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectCount {
    /// Live objects now.
    pub objects: usize,
    /// Whether any object was held since the watch started, even if it is gone again.
    pub ever_had: bool,
    /// How many times objects arrived (a count that rose, or a first object seen) since the
    /// watch started. It only grows, so a window can tell activity after its start from
    /// `ever_had` history before it.
    pub arrivals: u64,
    /// The namespaces a namespace-limited list reads, `None` for a list of the whole cluster.
    pub limited_to: Option<std::sync::Arc<[String]>>,
    /// Whether the namespaces changed since the watch's state last settled: a
    /// settled state read beside this count may belong to the namespaces read before.
    pub pending: bool,
}

/// Whether a watch in `state` has said all it will about its objects for now: listed, or
/// unavailable or refused for good.
pub fn settles(state: &SyncState) -> bool {
    matches!(state, SyncState::Synced | SyncState::Unavailable) || state.is_no_access()
}

#[derive(Default)]
pub struct UseTracker {
    kinds: HashMap<KindId, KindUse>,
    /// The namespaces each namespace-limited kind was last counted in.
    limits: HashMap<KindId, std::sync::Arc<[String]>>,
    /// The kinds whose count this window has read.
    seen: HashSet<KindId>,
    /// The kinds a watch already held objects of when this window first read them, with its
    /// `arrivals` then: its `ever_had` is from before the window (a warm watch the tracker came
    /// back to), so only later arrivals count as use.
    carried: HashMap<KindId, u64>,
    /// Whether this window began with a [`UseTracker::reset`], on watches that may be older.
    restarted: bool,
}

impl UseTracker {
    pub fn get(&self, id: &KindId) -> KindUse {
        self.kinds.get(id).copied().unwrap_or_default()
    }

    /// Starts a new window: what a watch held before it is not use. The next count read of a
    /// kind is its starting point.
    pub fn reset(&mut self) {
        self.restarted = true;
        self.kinds.clear();
        self.limits.clear();
        self.seen.clear();
        self.carried.clear();
    }

    /// Returns whether any entry's use changed. A kind that left `entries` (a CRD removed from
    /// discovery) is forgotten, so one created again follows the first-list rule. A tracker that
    /// reads a watch which held objects before it began (a warm watch kept across a cluster
    /// switch) starts from the count it reads, not from that watch's history. A kind listed namespace by namespace forgets
    /// what it was when its namespaces change, since the objects counted came from others. A
    /// kind with no count (no watch read, or an update with no counts at all, as after a
    /// discovery refresh) keeps what it was: no count says nothing about its namespaces.
    pub fn update<'a>(
        &mut self,
        entries: impl Iterator<Item = &'a NavEntry>,
        states: &[(KindId, SyncState)],
        counts: &[(KindId, ObjectCount)],
    ) -> bool {
        let states: HashMap<_, _> = states.iter().map(|(id, state)| (id, state)).collect();
        let counts: HashMap<_, _> = counts.iter().map(|(id, n)| (id, n)).collect();
        let mut changed = false;
        let entries: Vec<&NavEntry> = entries.collect();
        let current: HashSet<&KindId> = entries.iter().map(|e| &e.id).collect();
        let before = self.kinds.len();
        self.kinds.retain(|id, _| current.contains(id));
        self.limits.retain(|id, _| current.contains(id));
        self.seen.retain(|id| current.contains(id));
        self.carried.retain(|id, _| current.contains(id));
        changed |= self.kinds.len() != before;
        for entry in entries {
            let count = counts.get(&entry.id).copied();
            if let Some(count) = count
                && self.limits.get(&entry.id) != count.limited_to.as_ref()
            {
                self.seen.remove(&entry.id);
                self.carried.remove(&entry.id);
                let limit = count.limited_to.clone();
                match limit {
                    Some(limit) => self.limits.insert(entry.id.clone(), limit),
                    None => self.limits.remove(&entry.id),
                };
                changed |= self.kinds.remove(&entry.id).is_some();
            }
            if let Some(count) = count
                && self.restarted
                && self.seen.insert(entry.id.clone())
                && count.ever_had
                && count.objects == 0
            {
                self.carried.insert(entry.id.clone(), count.arrivals);
            }
            let since = self.carried.get(&entry.id).copied();
            let previous = self.get(&entry.id);
            let next = if !entry.watched_in_all_mode() {
                KindUse::NotInUse
            } else if previous == KindUse::InUse
                || count.is_some_and(|c| {
                    c.objects > 0 || (c.ever_had && since.is_none_or(|at| c.arrivals > at))
                })
            {
                KindUse::InUse
            } else if states.get(&entry.id).is_some_and(|state| settles(state))
                && !count.is_some_and(|c| c.pending)
            {
                KindUse::NotInUse
            } else {
                previous
            };
            if next != previous {
                self.kinds.insert(entry.id.clone(), next);
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RefusalCause;

    fn entry(id: KindId) -> NavEntry {
        NavEntry {
            label: id.plural().into(),
            kind: id.plural().into(),
            singular: String::new(),
            short_names: Vec::new(),
            api_version: "v1".into(),
            id,
            namespaced: true,
            listable: true,
            watchable: true,
        }
    }

    fn update(tracker: &mut UseTracker, entry: &NavEntry, state: SyncState, n: usize) -> bool {
        tracker.update(
            std::iter::once(entry),
            &[(entry.id.clone(), state)],
            &[(
                entry.id.clone(),
                ObjectCount {
                    objects: n,
                    ..ObjectCount::default()
                },
            )],
        )
    }

    fn update_with(tracker: &mut UseTracker, entry: &NavEntry, count: ObjectCount) -> bool {
        tracker.update(
            std::iter::once(entry),
            &[(entry.id.clone(), SyncState::Synced)],
            &[(entry.id.clone(), count)],
        )
    }

    fn failed(cause: RefusalCause) -> SyncState {
        SyncState::Failed {
            error: "refused".into(),
            cause: Some(cause),
        }
    }

    #[test]
    fn a_kind_is_unknown_until_its_first_list_or_final_denial() {
        let mut tracker = UseTracker::default();
        let pods = entry(KindId::pods());
        assert!(!tracker.update(std::iter::once(&pods), &[], &[]));
        for state in [
            SyncState::Idle,
            SyncState::Loading,
            SyncState::Reconnecting { error: None },
            SyncState::RetryingRefusal {
                error: "forbidden".into(),
                cause: Some(RefusalCause::Denied),
            },
            failed(RefusalCause::NotFound),
        ] {
            assert!(!update(&mut tracker, &pods, state, 0));
            assert_eq!(tracker.get(&pods.id), KindUse::Unknown);
        }
    }

    #[test]
    fn an_empty_kind_folds_once_and_its_first_object_brings_it_back() {
        let mut tracker = UseTracker::default();
        let pods = entry(KindId::pods());
        assert!(update(&mut tracker, &pods, SyncState::Synced, 0));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
        for state in [
            SyncState::Synced,
            SyncState::Reconnecting { error: None },
            SyncState::Loading,
            failed(RefusalCause::NotFound),
        ] {
            assert!(!update(&mut tracker, &pods, state, 0));
            assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
        }
        assert!(update(&mut tracker, &pods, SyncState::Loading, 1));
        assert_eq!(tracker.get(&pods.id), KindUse::InUse);
        for state in [
            SyncState::Synced,
            failed(RefusalCause::Denied),
            SyncState::Unavailable,
        ] {
            assert!(!update(&mut tracker, &pods, state, 0));
            assert_eq!(tracker.get(&pods.id), KindUse::InUse);
        }
    }

    #[test]
    fn final_denial_and_unavailability_fold_but_a_nonzero_count_wins() {
        let mut tracker = UseTracker::default();
        let pods = entry(KindId::pods());
        let namespaces = entry(KindId::namespaces());
        let both = [&pods, &namespaces];
        let states = [
            (pods.id.clone(), failed(RefusalCause::Denied)),
            (namespaces.id.clone(), SyncState::Unavailable),
        ];
        let counts: Vec<_> = both
            .iter()
            .map(|e| (e.id.clone(), ObjectCount::default()))
            .collect();
        assert!(tracker.update(both.into_iter(), &states, &counts));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
        assert_eq!(tracker.get(&namespaces.id), KindUse::NotInUse);
        assert!(update(&mut tracker, &pods, failed(RefusalCause::Denied), 1));
        assert_eq!(tracker.get(&pods.id), KindUse::InUse);
    }

    #[test]
    fn kinds_all_mode_leaves_out_fold_even_if_an_open_view_has_objects() {
        let mut tracker = UseTracker::default();
        let mut metrics = entry(KindId::new("metrics.k8s.io", "pods"));
        metrics.watchable = false;
        let mut reviews = entry(KindId::new("authorization.k8s.io", "subjectaccessreviews"));
        reviews.listable = false;
        let events = entry(KindId::new("events.k8s.io", "events"));
        for entry in [metrics, reviews, events] {
            assert!(update(&mut tracker, &entry, SyncState::Synced, 2));
            assert_eq!(tracker.get(&entry.id), KindUse::NotInUse);
        }
    }

    // A warm watch outlives a cluster switch with its `ever_had`: the tracker that comes back
    // starts from what the watch holds now.
    #[test]
    fn a_tracker_on_a_warm_watch_starts_from_the_current_count() {
        let warm = |objects| ObjectCount {
            objects,
            ever_had: true,
            ..ObjectCount::default()
        };
        let mut tracker = UseTracker::default();
        tracker.reset();
        let pods = entry(KindId::pods());
        assert!(update_with(&mut tracker, &pods, warm(0)));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
        assert!(!update_with(&mut tracker, &pods, warm(0)));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
        assert!(update_with(&mut tracker, &pods, warm(1)));
        assert_eq!(tracker.get(&pods.id), KindUse::InUse);
        tracker.reset();
        assert!(update_with(&mut tracker, &pods, warm(0)));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
    }

    // On a warm watch, an object that came and went after the window began still counts.
    #[test]
    fn a_warm_watch_that_gains_and_loses_an_object_between_reads_unfolds() {
        let warm = |arrivals| ObjectCount {
            ever_had: true,
            arrivals,
            ..ObjectCount::default()
        };
        let mut tracker = UseTracker::default();
        tracker.reset();
        let jobs = entry(KindId::new("batch", "jobs"));
        assert!(update_with(&mut tracker, &jobs, warm(3)));
        assert_eq!(tracker.get(&jobs.id), KindUse::NotInUse);
        assert!(update_with(&mut tracker, &jobs, warm(4)));
        assert_eq!(tracker.get(&jobs.id), KindUse::InUse);
    }

    // A CRD that leaves discovery and comes back is a new kind: its first list decides again.
    #[test]
    fn a_kind_that_leaves_discovery_is_forgotten() {
        let mut tracker = UseTracker::default();
        let pods = entry(KindId::pods());
        let gadgets = entry(KindId::new("example.com", "gadgets"));
        let both = [&pods, &gadgets];
        let states: Vec<_> = both
            .iter()
            .map(|e| (e.id.clone(), SyncState::Synced))
            .collect();
        let used = ObjectCount {
            objects: 1,
            ..ObjectCount::default()
        };
        let counts: Vec<_> = both.iter().map(|e| (e.id.clone(), used.clone())).collect();
        assert!(tracker.update(both.into_iter(), &states, &counts));
        assert!(tracker.update(std::iter::once(&pods), &[], &[]));
        assert_eq!(tracker.get(&gadgets.id), KindUse::Unknown);
        assert_eq!(tracker.get(&pods.id), KindUse::InUse);
        let loading = [(gadgets.id.clone(), SyncState::Loading)];
        assert!(!tracker.update(
            [&pods, &gadgets].into_iter(),
            &loading,
            &[(gadgets.id.clone(), ObjectCount::default())]
        ));
        assert_eq!(tracker.get(&gadgets.id), KindUse::Unknown);
        assert!(!tracker.update(std::iter::once(&pods), &[], &[]));
    }

    #[test]
    fn reset_forgets_both_empty_and_used_kinds() {
        let mut tracker = UseTracker::default();
        let pods = entry(KindId::pods());
        let namespaces = entry(KindId::namespaces());
        assert!(update(&mut tracker, &pods, SyncState::Synced, 1));
        assert!(update(&mut tracker, &namespaces, SyncState::Synced, 0));
        tracker.reset();
        assert_eq!(tracker.get(&pods.id), KindUse::Unknown);
        assert_eq!(tracker.get(&namespaces.id), KindUse::Unknown);
    }

    // covers UP-57: a kind that gained and lost its only object between two reads still unfolds.
    #[test]
    fn an_object_that_came_and_went_between_reads_counts() {
        let mut tracker = UseTracker::default();
        let jobs = entry(KindId::new("batch", "jobs"));
        let seen = ObjectCount {
            objects: 0,
            ever_had: true,
            arrivals: 0,
            limited_to: None,
            pending: false,
        };
        assert!(update_with(&mut tracker, &jobs, seen));
        assert_eq!(tracker.get(&jobs.id), KindUse::InUse);
    }

    // covers UP-57: a namespace-limited kind forgets its use when its namespaces change, and a
    // cluster-wide kind keeps it.
    #[test]
    fn a_namespace_limited_kind_forgets_its_use_when_the_namespaces_change() {
        let limited = |namespaces: &[&str], objects| ObjectCount {
            objects,
            ever_had: objects > 0,
            arrivals: 0,
            limited_to: Some(namespaces.iter().map(|n| (*n).to_owned()).collect()),
            pending: false,
        };
        let mut tracker = UseTracker::default();
        let pods = entry(KindId::pods());
        assert!(update_with(&mut tracker, &pods, limited(&["a"], 2)));
        assert_eq!(tracker.get(&pods.id), KindUse::InUse);
        assert!(!update_with(&mut tracker, &pods, limited(&["a"], 0)));
        assert_eq!(tracker.get(&pods.id), KindUse::InUse);
        // The filter moves to an empty namespace: used before, not in use now.
        assert!(update_with(&mut tracker, &pods, limited(&["b"], 0)));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);

        let mut tracker = UseTracker::default();
        let jobs = entry(KindId::new("batch", "jobs"));
        assert!(update(&mut tracker, &jobs, SyncState::Synced, 1));
        assert!(!update(&mut tracker, &jobs, SyncState::Synced, 0));
        assert_eq!(tracker.get(&jobs.id), KindUse::InUse);
    }

    // An update with no counts (a discovery refresh) is no change of namespaces: a folded
    // namespace-limited kind stays folded, and the next count of the same namespaces keeps it so.
    #[test]
    fn an_update_without_counts_keeps_a_namespace_limited_kind() {
        let empty_in_a = ObjectCount {
            objects: 0,
            ever_had: false,
            arrivals: 0,
            limited_to: Some(std::sync::Arc::from(["a".to_owned()])),
            pending: false,
        };
        let mut tracker = UseTracker::default();
        let pods = entry(KindId::pods());
        assert!(update_with(&mut tracker, &pods, empty_in_a.clone()));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
        assert!(!tracker.update(std::iter::once(&pods), &[], &[]));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
        let loading = (pods.id.clone(), SyncState::Loading);
        let counts = [(pods.id.clone(), empty_in_a)];
        assert!(!tracker.update(std::iter::once(&pods), &[loading], &counts));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
    }

    // A settled state read beside the count of namespaces that have not listed yet (the filter
    // changed between the two reads) folds nothing; the new namespaces' own list does.
    #[test]
    fn a_settled_state_from_the_previous_namespaces_folds_nothing() {
        let limited = |ns: &str, objects, pending| ObjectCount {
            objects,
            ever_had: objects > 0,
            arrivals: 0,
            limited_to: Some(std::sync::Arc::from([ns.to_owned()])),
            pending,
        };
        let mut tracker = UseTracker::default();
        let pods = entry(KindId::pods());
        assert!(update_with(&mut tracker, &pods, limited("a", 2, false)));
        assert_eq!(tracker.get(&pods.id), KindUse::InUse);
        assert!(update_with(&mut tracker, &pods, limited("b", 0, true)));
        assert_eq!(tracker.get(&pods.id), KindUse::Unknown);
        let loading = [(pods.id.clone(), SyncState::Loading)];
        let counts = [(pods.id.clone(), limited("b", 0, true))];
        assert!(!tracker.update(std::iter::once(&pods), &loading, &counts));
        assert_eq!(tracker.get(&pods.id), KindUse::Unknown);
        assert!(update_with(&mut tracker, &pods, limited("b", 0, false)));
        assert_eq!(tracker.get(&pods.id), KindUse::NotInUse);
    }
}
