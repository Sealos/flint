//! Which `ExternalSecret`s behind a store the next refresh from the screen covers (UP-131). One
//! refresh covers at most [`MAX_TARGETS`], so a store with more is refreshed in batches: each
//! takes those no batch before it went through, and once all were, the next starts over.

use std::collections::{BTreeMap, BTreeSet};

use flint_core::external_secrets::StoreKey;
use flint_core::external_secrets::refresh::{MAX_TARGETS, RefreshResult, RefreshTarget, stops_all};

/// What one refresh behind a store covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub targets: Vec<RefreshTarget>,
    /// Left for another refresh, beyond [`MAX_TARGETS`].
    pub left_out: usize,
    /// Not included, as an earlier batch went through them.
    pub before: usize,
}

/// The stores being refreshed in batches, and what their batches went through. Kept with the
/// open screen only.
#[derive(Debug, Default)]
pub struct Batches(BTreeMap<StoreKey, BTreeSet<RefreshTarget>>);

impl Batches {
    /// The next batch of `targets`, everything to refresh behind `store` now.
    pub fn next(&self, store: &StoreKey, targets: Vec<RefreshTarget>) -> Batch {
        let all = targets.len();
        let mut rest = targets.clone();
        if let Some(done) = self.0.get(store) {
            rest.retain(|target| !done.contains(target));
        }
        if rest.is_empty() {
            rest = targets;
        }
        let before = all - rest.len();
        let left_out = rest.len().saturating_sub(MAX_TARGETS);
        rest.truncate(MAX_TARGETS);
        Batch {
            targets: rest,
            left_out,
            before,
        }
    }

    /// Remembers what a batch behind `store` went through, or forgets the store once no target is
    /// left for another.
    pub fn went_through(
        &mut self,
        store: &StoreKey,
        left_out: usize,
        results: &[(RefreshTarget, RefreshResult)],
    ) {
        let waiting = results.iter().any(|(_, result)| !tried(result));
        if left_out == 0 && !(waiting && self.0.contains_key(store)) {
            self.0.remove(store);
            return;
        }
        let done = results.iter().filter(|(_, result)| tried(result));
        self.0
            .entry(store.clone())
            .or_default()
            .extend(done.map(|(target, _)| target.clone()));
    }
}

/// Whether the target had its turn. One that failed or was refused by itself had: taking it first
/// again would keep the targets after it from ever being reached. One the write gate stopped the
/// run at, or after, had not.
fn tried(result: &RefreshResult) -> bool {
    match result {
        RefreshResult::NotTried => false,
        RefreshResult::Failed(error) => !stops_all(error),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use flint_core::external_secrets::StoreScope;
    use flint_core::write::WriteError;

    use super::*;

    fn store() -> StoreKey {
        StoreKey {
            scope: StoreScope::Cluster,
            name: "vault".into(),
        }
    }

    fn targets(range: std::ops::Range<usize>) -> Vec<RefreshTarget> {
        range
            .map(|n| RefreshTarget {
                namespace: "shop".into(),
                name: format!("es{n:03}"),
                uid: None,
            })
            .collect()
    }

    /// `batch` run, each target failing by itself.
    fn run(batch: &Batch) -> Vec<(RefreshTarget, RefreshResult)> {
        let failed = RefreshResult::Failed(WriteError::Conflict);
        let ran = batch.targets.iter().map(|t| (t.clone(), failed.clone()));
        ran.collect()
    }

    // covers UP-131: with 150 targets that all stay failing, the second refresh covers the 50 the
    // first left out, and the third starts over.
    #[test]
    fn the_second_batch_takes_what_the_first_left_out() {
        let mut batches = Batches::default();
        let first = batches.next(&store(), targets(0..150));
        assert_eq!(first.targets, targets(0..100));
        assert_eq!((first.left_out, first.before), (50, 0));
        batches.went_through(&store(), first.left_out, &run(&first));

        let second = batches.next(&store(), targets(0..150));
        assert_eq!(second.targets, targets(100..150));
        assert_eq!((second.left_out, second.before), (0, 100));
        batches.went_through(&store(), second.left_out, &run(&second));

        assert_eq!(batches.next(&store(), targets(0..150)), first);
    }

    // covers UP-131: a target the gate stopped the run at, and those after it, come next.
    #[test]
    fn targets_the_run_did_not_reach_are_not_passed_over() {
        let mut batches = Batches::default();
        let first = batches.next(&store(), targets(0..150));
        let mut results = run(&first);
        results[98].1 = RefreshResult::Failed(WriteError::ConnectionChanged);
        results[99].1 = RefreshResult::NotTried;
        batches.went_through(&store(), first.left_out, &results);
        assert_eq!(
            batches.next(&store(), targets(0..150)).targets,
            targets(98..150)
        );
    }

    // covers UP-131: a store that fits one refresh is always refreshed whole.
    #[test]
    fn a_small_store_is_not_split() {
        let mut batches = Batches::default();
        let batch = batches.next(&store(), targets(0..3));
        let mut results = run(&batch);
        results[2].1 = RefreshResult::NotTried;
        batches.went_through(&store(), batch.left_out, &results);
        assert_eq!(batches.next(&store(), targets(0..4)).targets, targets(0..4));
    }
}
